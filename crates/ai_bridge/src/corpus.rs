//! Sanitized offline corpus + scripted headless benchmark
//! (step 5 of the Gemini sequence, ADR-0074).
//!
//! The corpus under `tests/corpus/<fixture>/` holds small
//! fictional HTML pages, a scripted `task.json`, and a
//! committed `baseline.json` scorecard. The benchmark runs
//! each fixture through the *real* agent path — a spawned
//! `tab_renderer`, `GatedTabClient`, `dispatch_gated_*`,
//! `PolicyEngine`, and `VerifiedFrame` provenance — with no
//! LLM and no network beyond a loopback fixture server that
//! only serves `.html` files inside the fixture directory.
//! It therefore locks engine + policy + loop behavior; it
//! says nothing about model quality, which the subagent
//! loop tests cover separately.
//!
//! Each fixture runs observe -> verify -> act -> verify:
//! a fresh snapshot before every step, scripted actions
//! with an expected outcome (including expected refusals:
//! password, occluded, hidden, readonly, cross-origin,
//! rejected confirmation), and a final verified capture.
//! The scorecard reports deterministic fields (steps,
//! epochs, frame hashes, PNG diff percent between the
//! initial and final frames, layout-box accuracy against
//! the baseline boxes, taint flags, redaction count) that
//! must match the committed baseline in both directions —
//! a regression and an unexpected improvement both fail
//! until the baseline is promoted with the explicit
//! `--promote-baseline` flag and reviewed. Capture and
//! hit-test (snapshot actionability extraction) latency
//! p95 are reported but never gated: CI machines vary.
//!
//! Bounds are hard caps, not hints: fixture/file/step/
//! text/viewport/sample counts and a per-fixture timeout
//! keep memory and wall time finite, and every cap breach
//! is an explicit error, never a silent truncation.
//! Scorecard failure notes carry fixture/step/outcome
//! metadata only — never page text, origins, or rects.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use ipc_proto::messages::{AgentAction, MouseButton};
use ipc_proto::types::{ObservedSnapshot, SemanticNode, SemanticRole, TabId};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use crate::dispatch::ModalPrompt;
use crate::policy::{PolicyEngine, SessionPolicy};
use crate::subagent::SubagentTabHandle;
use crate::tab_client::GatedTabClient;

/// Cap on fixture directories in one corpus run. The
/// committed corpus holds 5-8; the runner allows a little
/// headroom and single-fixture temp corpora in tests.
pub const MAX_CORPUS_FIXTURES: usize = 16;
/// Cap on files inside one fixture directory.
pub const MAX_FIXTURE_FILES: usize = 32;
/// Cap on one corpus file (page, task, or baseline).
pub const MAX_CORPUS_FILE_BYTES: u64 = 256 * 1024;
/// Cap on the whole corpus tree.
pub const MAX_CORPUS_TOTAL_BYTES: u64 = 4 * 1024 * 1024;
/// Cap on scripted steps per fixture.
pub const MAX_TASK_STEPS: usize = 64;
/// Cap on one typed/expected text field in `task.json`.
pub const MAX_TASK_TEXT_CHARS: usize = 4096;
/// Cap on baseline layout boxes per fixture.
pub const MAX_BASELINE_BOXES: usize = 64;
/// Cap on latency samples per fixture.
pub const MAX_LATENCY_SAMPLES: usize = 50;
/// Default latency samples (capture + hit-test p95).
/// Ten keeps a debug-build corpus run bounded (one
/// 800x600 CPU capture is ~0.9s unoptimized) while still
/// giving a nearest-rank p95; `--latency-samples` raises
/// it up to the cap for a finer distribution.
pub const DEFAULT_LATENCY_SAMPLES: usize = 10;
/// Layout-box accuracy tolerance, matching the Chromium
/// oracle threshold (ADR-0071).
pub const LAYOUT_BOX_TOLERANCE_PX: f64 = 2.0;
/// Requests one fixture server will answer before it
/// stops accepting: navigation plus link/form hops for a
/// bounded task never legitimately exceed this.
const MAX_FIXTURE_SERVER_REQUESTS: usize = 256;

// ---------------------------------------------------------------------
// Task definition (`task.json`)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CorpusViewport {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CorpusTask {
    pub name: String,
    /// Start page, a relative `.html` path inside the
    /// fixture directory.
    pub start: String,
    pub viewport: CorpusViewport,
    pub steps: Vec<CorpusStep>,
}

/// Semantic role a step targets, matched against the
/// snapshot exactly. Names are fixture-authored labels
/// (aria-label / button or link text), never node ids:
/// ids are an implementation detail the corpus must not
/// lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CorpusRole {
    Button,
    Link,
    TextInput,
    PasswordInput,
    #[serde(rename = "textarea")]
    TextArea,
    Checkbox,
    Radio,
    Select,
    Heading,
    Text,
    Generic,
}

impl CorpusRole {
    fn matches(self, role: SemanticRole) -> bool {
        match self {
            CorpusRole::Button => role == SemanticRole::Button,
            CorpusRole::Link => role == SemanticRole::Link,
            CorpusRole::TextInput => role == SemanticRole::TextInput { is_password: false },
            CorpusRole::PasswordInput => role == SemanticRole::TextInput { is_password: true },
            CorpusRole::TextArea => role == SemanticRole::TextArea,
            CorpusRole::Checkbox => role == SemanticRole::Checkbox,
            CorpusRole::Radio => role == SemanticRole::Radio,
            CorpusRole::Select => role == SemanticRole::Select,
            CorpusRole::Heading => matches!(role, SemanticRole::Heading { .. }),
            CorpusRole::Text => role == SemanticRole::Text,
            CorpusRole::Generic => role == SemanticRole::GenericInteractive,
        }
    }
}

/// Stable role string for baseline layout boxes.
fn role_name(role: SemanticRole) -> &'static str {
    match role {
        SemanticRole::Document => "document",
        SemanticRole::Navigation => "navigation",
        SemanticRole::Dialog => "dialog",
        SemanticRole::Heading { .. } => "heading",
        SemanticRole::Button => "button",
        SemanticRole::Link => "link",
        SemanticRole::TextInput { is_password: false } => "text_input",
        SemanticRole::TextInput { is_password: true } => "password_input",
        SemanticRole::TextArea => "textarea",
        SemanticRole::Checkbox => "checkbox",
        SemanticRole::Radio => "radio",
        SemanticRole::Select => "select",
        SemanticRole::Image => "image",
        SemanticRole::Canvas => "canvas",
        SemanticRole::Text => "text",
        SemanticRole::GenericInteractive => "generic",
    }
}

/// Expected outcome of an action step. Refusals are
/// first-class expectations: a corpus of only happy paths
/// would not lock the policy gates it exists to prove.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpectedOutcome {
    Ok,
    /// `PolicyEngine` hard-denied before IPC.
    PolicyDenied,
    /// Policy required confirmation and the harness
    /// rejected the modal; the action never dispatched.
    ConfirmationRejected,
    /// Policy allowed, the renderer refused at dispatch
    /// (defense in depth).
    RendererRejected,
    /// The target is absent from the verified snapshot
    /// (hidden/clipped/fully occluded): there is no node
    /// an agent could act on.
    NodeAbsent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepExpect {
    pub outcome: ExpectedOutcome,
    /// Case-insensitive substring the refusal message
    /// must contain (variant/reason words only; the raw
    /// message never reaches the scorecard).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<String>,
}

impl Default for StepExpect {
    fn default() -> Self {
        Self {
            outcome: ExpectedOutcome::Ok,
            contains: None,
        }
    }
}

/// How the harness answers a policy confirmation modal
/// for one step. Absent means no modal is expected: the
/// responder rejects by default and an unexpected prompt
/// fails the step. Approval is only ever this explicit
/// per-step harness decision, never a default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmMode {
    Approve,
    Reject,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CorpusStep {
    /// Observe: fresh snapshot; every `present` substring
    /// appears in some node name/value, no `absent`
    /// substring does, and the URL contains the given
    /// path fragment when set.
    Observe {
        #[serde(default)]
        present: Vec<String>,
        #[serde(default)]
        absent: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url_contains: Option<String>,
    },
    Click {
        role: CorpusRole,
        name: String,
        #[serde(default)]
        expect: StepExpect,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm: Option<ConfirmMode>,
    },
    TypeText {
        role: CorpusRole,
        name: String,
        text: String,
        #[serde(default)]
        clear_first: bool,
        #[serde(default)]
        press_enter: bool,
        #[serde(default)]
        expect: StepExpect,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm: Option<ConfirmMode>,
    },
    ScrollToNode {
        role: CorpusRole,
        name: String,
        #[serde(default)]
        expect: StepExpect,
    },
    ScrollContainer {
        role: CorpusRole,
        name: String,
        #[serde(default)]
        delta_x: f32,
        #[serde(default)]
        delta_y: f32,
        #[serde(default)]
        expect: StepExpect,
    },
    /// Navigate through `dispatch_gated_navigate`. `url`
    /// is a relative corpus path or an absolute loopback
    /// URL (the cross-origin refusal case); anything else
    /// is rejected at parse time.
    Navigate {
        url: String,
        #[serde(default)]
        expect: StepExpect,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm: Option<ConfirmMode>,
    },
    /// Verify one node's snapshot state.
    ExpectNode {
        role: CorpusRole,
        name: String,
        #[serde(default = "default_true")]
        present: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actionable: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_equals: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focused: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disabled: Option<bool>,
    },
    /// Verified capture at the task viewport: provenance
    /// must be present and epoch-matched (enforced by
    /// `capture_verified_frame_png` + policy), taint flags
    /// must include every named flag, and the redaction
    /// count must sit in the given range.
    Capture {
        #[serde(default)]
        expect_flags_contains: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        redactions_min: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        redactions_max: Option<usize>,
    },
}

fn default_true() -> bool {
    true
}

impl CorpusStep {
    fn kind(&self) -> &'static str {
        match self {
            CorpusStep::Observe { .. } => "observe",
            CorpusStep::Click { .. } => "click",
            CorpusStep::TypeText { .. } => "type_text",
            CorpusStep::ScrollToNode { .. } => "scroll_to_node",
            CorpusStep::ScrollContainer { .. } => "scroll_container",
            CorpusStep::Navigate { .. } => "navigate",
            CorpusStep::ExpectNode { .. } => "expect_node",
            CorpusStep::Capture { .. } => "capture",
        }
    }

    fn is_action(&self) -> bool {
        matches!(
            self,
            CorpusStep::Click { .. }
                | CorpusStep::TypeText { .. }
                | CorpusStep::ScrollToNode { .. }
                | CorpusStep::ScrollContainer { .. }
                | CorpusStep::Navigate { .. }
        )
    }
}

/// Allowed keys per step kind. Checked manually before
/// serde runs: internally-tagged enums cannot reliably
/// `deny_unknown_fields`, and an unknown or misspelled
/// field must be an explicit parse error, never a step
/// that silently does less than the author wrote.
fn step_allowed_keys(kind: &str) -> Option<&'static [&'static str]> {
    match kind {
        "observe" => Some(&["kind", "present", "absent", "url_contains"]),
        "click" => Some(&["kind", "role", "name", "expect", "confirm"]),
        "type_text" => Some(&[
            "kind",
            "role",
            "name",
            "text",
            "clear_first",
            "press_enter",
            "expect",
            "confirm",
        ]),
        "scroll_to_node" => Some(&["kind", "role", "name", "expect"]),
        "scroll_container" => Some(&["kind", "role", "name", "delta_x", "delta_y", "expect"]),
        "navigate" => Some(&["kind", "url", "expect", "confirm"]),
        "expect_node" => Some(&[
            "kind",
            "role",
            "name",
            "present",
            "actionable",
            "value_equals",
            "focused",
            "disabled",
        ]),
        "capture" => Some(&[
            "kind",
            "expect_flags_contains",
            "redactions_min",
            "redactions_max",
        ]),
        _ => None,
    }
}

/// Parse and validate one `task.json`. Every structural
/// problem (unknown kind/field, missing field, cap
/// breach, inconsistent expect/confirm pair, non-loopback
/// absolute URL) is an explicit error naming the step.
pub fn parse_task(json: &str) -> Result<CorpusTask, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|err| format!("task.json is not valid JSON: {err}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "task.json must be a JSON object".to_string())?;
    for key in object.keys() {
        if !matches!(key.as_str(), "name" | "start" | "viewport" | "steps") {
            return Err(format!("task.json has unknown field {key:?}"));
        }
    }
    let steps = object
        .get("steps")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "task.json steps must be an array".to_string())?;
    for (index, step) in steps.iter().enumerate() {
        let step_object = step
            .as_object()
            .ok_or_else(|| format!("step {index} must be a JSON object"))?;
        let kind = step_object
            .get("kind")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("step {index} is missing its kind"))?;
        let allowed = step_allowed_keys(kind)
            .ok_or_else(|| format!("step {index} has unknown kind {kind:?}"))?;
        for key in step_object.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(format!("step {index} ({kind}) has unknown field {key:?}"));
            }
        }
        if let Some(expect) = step_object.get("expect") {
            let expect_object = expect
                .as_object()
                .ok_or_else(|| format!("step {index} expect must be an object"))?;
            for key in expect_object.keys() {
                if !matches!(key.as_str(), "outcome" | "contains") {
                    return Err(format!("step {index} expect has unknown field {key:?}"));
                }
            }
        }
    }
    let task: CorpusTask =
        serde_json::from_value(value).map_err(|err| format!("task.json shape error: {err}"))?;
    validate_task(&task)?;
    Ok(task)
}

fn check_text(field: &str, text: &str) -> Result<(), String> {
    if text.chars().count() > MAX_TASK_TEXT_CHARS {
        return Err(format!(
            "{field} exceeds the {MAX_TASK_TEXT_CHARS}-char cap"
        ));
    }
    Ok(())
}

fn check_name(index: usize, name: &str) -> Result<(), String> {
    if name.trim().is_empty() || name.chars().count() > 128 {
        return Err(format!("step {index} name must be 1..=128 chars"));
    }
    Ok(())
}

fn check_expect_confirm(
    index: usize,
    expect: &StepExpect,
    confirm: Option<ConfirmMode>,
) -> Result<(), String> {
    if let Some(contains) = &expect.contains {
        check_text(&format!("step {index} expect.contains"), contains)?;
        if expect.outcome == ExpectedOutcome::Ok {
            return Err(format!(
                "step {index} expect.contains only applies to a refusal outcome"
            ));
        }
    }
    match (expect.outcome, confirm) {
        (ExpectedOutcome::ConfirmationRejected, Some(ConfirmMode::Reject)) => Ok(()),
        (ExpectedOutcome::ConfirmationRejected, _) => Err(format!(
            "step {index} expects confirmation_rejected but does not set confirm=reject"
        )),
        (_, Some(ConfirmMode::Reject)) => Err(format!(
            "step {index} sets confirm=reject without expecting confirmation_rejected"
        )),
        (ExpectedOutcome::Ok, Some(ConfirmMode::Approve)) => Ok(()),
        (_, Some(ConfirmMode::Approve)) => Err(format!(
            "step {index} sets confirm=approve but does not expect ok"
        )),
        (_, None) => Ok(()),
    }
}

/// A relative corpus path: no scheme, no leading `//`,
/// no parent/root components, `.html` only.
fn is_relative_html_path(path: &str) -> bool {
    if path.is_empty() || path.contains('\\') || path.contains("://") || path.starts_with("//") {
        return false;
    }
    let candidate = Path::new(path);
    candidate.extension().is_some_and(|ext| ext == "html")
        && candidate
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

/// True for `http://127.0.0.1[:port]`, `http://localhost`,
/// and `http://[::1]` URLs — the only absolute URLs a
/// corpus fixture may name.
pub fn is_loopback_http_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or(host);
    let bare = if let Some(stripped) = host.strip_prefix('[') {
        stripped.split(']').next().unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
    };
    matches!(bare, "127.0.0.1" | "localhost" | "::1")
}

fn validate_task(task: &CorpusTask) -> Result<(), String> {
    if task.name.is_empty()
        || task.name.len() > 64
        || !task
            .name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err("task name must be [a-z0-9-], 1..=64 chars".to_string());
    }
    if !is_relative_html_path(&task.start) {
        return Err(format!(
            "task start {:?} must be a relative .html path inside the fixture",
            task.start
        ));
    }
    if !(320..=1280).contains(&task.viewport.width) || !(240..=720).contains(&task.viewport.height)
    {
        return Err("task viewport must be within 320..=1280 x 240..=720".to_string());
    }
    if task.steps.is_empty() || task.steps.len() > MAX_TASK_STEPS {
        return Err(format!("task steps must be 1..={MAX_TASK_STEPS}"));
    }
    if !task.steps.iter().any(|step| step.is_action()) {
        return Err("task must contain at least one action step".to_string());
    }
    for (index, step) in task.steps.iter().enumerate() {
        match step {
            CorpusStep::Observe {
                present,
                absent,
                url_contains,
            } => {
                if present.is_empty() && absent.is_empty() && url_contains.is_none() {
                    return Err(format!("step {index} observe checks nothing"));
                }
                for text in present.iter().chain(absent.iter()) {
                    check_text(&format!("step {index} observe text"), text)?;
                    if text.is_empty() {
                        return Err(format!("step {index} observe text must not be empty"));
                    }
                }
            }
            CorpusStep::Click {
                name,
                expect,
                confirm,
                ..
            } => {
                check_name(index, name)?;
                check_expect_confirm(index, expect, *confirm)?;
            }
            CorpusStep::TypeText {
                name,
                text,
                expect,
                confirm,
                ..
            } => {
                check_name(index, name)?;
                check_text(&format!("step {index} text"), text)?;
                check_expect_confirm(index, expect, *confirm)?;
            }
            CorpusStep::ScrollToNode { name, expect, .. } => {
                check_name(index, name)?;
                check_expect_confirm(index, expect, None)?;
            }
            CorpusStep::ScrollContainer {
                name,
                delta_x,
                delta_y,
                expect,
                ..
            } => {
                check_name(index, name)?;
                if !delta_x.is_finite()
                    || !delta_y.is_finite()
                    || delta_x.abs() > 100_000.0
                    || delta_y.abs() > 100_000.0
                {
                    return Err(format!("step {index} scroll delta out of bounds"));
                }
                check_expect_confirm(index, expect, None)?;
            }
            CorpusStep::Navigate {
                url,
                expect,
                confirm,
            } => {
                if !is_relative_html_path(url) && !is_loopback_http_url(url) {
                    return Err(format!(
                        "step {index} navigate url must be a relative .html path or a loopback http URL"
                    ));
                }
                check_expect_confirm(index, expect, *confirm)?;
            }
            CorpusStep::ExpectNode {
                name,
                present,
                actionable,
                value_equals,
                focused,
                disabled,
                ..
            } => {
                check_name(index, name)?;
                if !present
                    && (actionable.is_some()
                        || value_equals.is_some()
                        || focused.is_some()
                        || disabled.is_some())
                {
                    return Err(format!(
                        "step {index} expect_node present=false cannot also assert node state"
                    ));
                }
                if let Some(value) = value_equals {
                    check_text(&format!("step {index} value_equals"), value)?;
                }
            }
            CorpusStep::Capture {
                expect_flags_contains,
                redactions_min,
                redactions_max,
            } => {
                const KNOWN_FLAGS: &[&str] = &[
                    "hidden_text_suppressed",
                    "camouflaged_text_suppressed",
                    "password_field_present",
                    "region_redacted",
                    "cross_origin_subresource",
                    "aria_hidden_suppressed",
                ];
                for flag in expect_flags_contains {
                    if !KNOWN_FLAGS.contains(&flag.as_str()) {
                        return Err(format!("step {index} capture names unknown taint flag"));
                    }
                }
                if let (Some(min), Some(max)) = (redactions_min, redactions_max) {
                    if min > max {
                        return Err(format!("step {index} capture redaction range is empty"));
                    }
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Corpus sanitization gate
// ---------------------------------------------------------------------

/// One sanitization violation: corpus-relative file plus
/// rule name. The matched content is never carried — a
/// credential pattern hit must not echo the credential
/// into logs or scorecards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SanitizerViolation {
    pub file: String,
    pub rule: &'static str,
}

fn violation(file: &str, rule: &'static str) -> SanitizerViolation {
    SanitizerViolation {
        file: file.to_string(),
        rule,
    }
}

/// Recursively list corpus files (relative paths),
/// enforcing depth/file-count/size/extension/symlink
/// caps as violations rather than panics.
fn collect_corpus_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    files: &mut Vec<PathBuf>,
    violations: &mut Vec<SanitizerViolation>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        violations.push(violation(
            &dir.strip_prefix(root).unwrap_or(dir).display().to_string(),
            "unreadable_directory",
        ));
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string();
        let Ok(file_type) = entry.file_type() else {
            violations.push(violation(&relative, "unreadable_entry"));
            continue;
        };
        if file_type.is_symlink() {
            violations.push(violation(&relative, "symlink_not_allowed"));
            continue;
        }
        if file_type.is_dir() {
            if depth >= 2 {
                violations.push(violation(&relative, "directory_too_deep"));
                continue;
            }
            collect_corpus_files(root, &path, depth + 1, files, violations);
        } else if file_type.is_file() {
            files.push(path);
        }
    }
}

/// Scan the whole corpus tree and return every
/// sanitization violation (empty = clean). This is a
/// gate, not a promise: external URLs, subresource
/// references, credential/email/phone/card patterns,
/// oversized files, and pages without a fictional label
/// all refuse the benchmark before any renderer spawns.
pub fn sanitize_corpus_dir(corpus_dir: &Path) -> Vec<SanitizerViolation> {
    let mut violations = Vec::new();
    let mut files = Vec::new();
    collect_corpus_files(corpus_dir, corpus_dir, 0, &mut files, &mut violations);
    files.sort();
    if files.len() > MAX_CORPUS_FIXTURES * MAX_FIXTURE_FILES {
        violations.push(violation(".", "too_many_files"));
    }
    let mut total_bytes: u64 = 0;
    for path in &files {
        let relative = path
            .strip_prefix(corpus_dir)
            .unwrap_or(path)
            .display()
            .to_string();
        let extension = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(extension.as_str(), "html" | "json" | "md") {
            violations.push(violation(&relative, "unsupported_extension"));
            continue;
        }
        let Ok(metadata) = std::fs::metadata(path) else {
            violations.push(violation(&relative, "unreadable_file"));
            continue;
        };
        total_bytes = total_bytes.saturating_add(metadata.len());
        if metadata.len() > MAX_CORPUS_FILE_BYTES {
            violations.push(violation(&relative, "file_too_large"));
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            violations.push(violation(&relative, "unreadable_file"));
            continue;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            violations.push(violation(&relative, "invalid_utf8"));
            continue;
        };
        sanitize_text(&relative, &extension, text, &mut violations);
    }
    if total_bytes > MAX_CORPUS_TOTAL_BYTES {
        violations.push(violation(".", "corpus_too_large"));
    }
    violations
}

fn sanitize_text(
    file: &str,
    extension: &str,
    text: &str,
    violations: &mut Vec<SanitizerViolation>,
) {
    let lower = text.to_ascii_lowercase();

    // External URLs: every http(s) occurrence must be
    // loopback. Other schemes that could fetch or execute
    // are refused outright.
    for scheme in ["http://", "https://"] {
        let mut rest = lower.as_str();
        while let Some(at) = rest.find(scheme) {
            let after = &rest[at + scheme.len()..];
            let host = after
                .split([
                    '/', '?', '#', '"', '\'', '<', '>', ' ', '\t', '\n', '\r', ')',
                ])
                .next()
                .unwrap_or("");
            let bare = if let Some(stripped) = host.strip_prefix('[') {
                stripped.split(']').next().unwrap_or("")
            } else {
                host.split(':').next().unwrap_or("")
            };
            if !matches!(bare, "127.0.0.1" | "localhost" | "::1") {
                violations.push(violation(file, "external_url"));
            }
            rest = after;
        }
    }
    for banned in [
        "file://",
        "javascript:",
        "vbscript:",
        "data:text",
        "data:image",
        "ws://",
        "wss://",
        "ftp://",
    ] {
        if lower.contains(banned) {
            violations.push(violation(file, "forbidden_scheme"));
        }
    }

    if extension == "html" {
        // Inline script/style only: no subresource of any
        // kind, so a fixture can never pull content the
        // sanitizer did not see.
        for banned in [
            "<script src",
            "<img",
            "<iframe",
            "<link",
            "<video",
            "<audio",
            "<source",
            "<embed",
            "<object",
            "@import",
            "url(",
            "src=",
            "src =",
            "=\"//",
            "='//",
        ] {
            if lower.contains(banned) {
                violations.push(violation(file, "subresource_reference"));
            }
        }
        if !lower.contains("fictional") {
            violations.push(violation(file, "missing_fictional_label"));
        }
    }

    if looks_like_credential(text, &lower) {
        violations.push(violation(file, "credential_pattern"));
    }
    if looks_like_email(text) {
        violations.push(violation(file, "email_pattern"));
    }
    if looks_like_phone(text) {
        violations.push(violation(file, "phone_pattern"));
    }
    if looks_like_card_number(text) {
        violations.push(violation(file, "card_number_pattern"));
    }
}

fn looks_like_credential(text: &str, lower: &str) -> bool {
    // Token prefixes, same spirit as the policy engine's
    // `looks_like_sensitive_secret`, widened for a gate
    // that scans committed files.
    const PREFIXES: &[&str] = &[
        "sk-",
        "ghp_",
        "github_pat_",
        "akia",
        "xoxb-",
        "xoxp-",
        "glpat-",
        "aiza",
        "bearer ",
    ];
    for prefix in PREFIXES {
        let mut rest = lower;
        while let Some(at) = rest.find(prefix) {
            // Require a token-like tail so prose mentioning
            // a prefix shape alone does not trip the gate.
            let tail = &rest[at + prefix.len()..];
            let token_chars = tail
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                .count();
            if token_chars >= 8 {
                return true;
            }
            rest = tail;
        }
    }
    if lower.contains("begin") && lower.contains("private key") {
        return true;
    }
    // JWT shape: eyJ + long base64url run.
    let mut rest = text;
    while let Some(at) = rest.find("eyJ") {
        let tail = &rest[at + 3..];
        let run = tail
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .count();
        if run >= 16 {
            return true;
        }
        rest = tail;
    }
    // key = "value" / key: "value" assignments for
    // credential-shaped keys with a non-trivial value.
    for key in [
        "api_key", "apikey", "api-key", "secret", "token", "password", "passwd",
    ] {
        let mut rest = lower;
        while let Some(at) = rest.find(key) {
            let after = rest[at + key.len()..].trim_start();
            if let Some(after) = after.strip_prefix(['=', ':']) {
                let after = after.trim_start();
                if let Some(quoted) = after.strip_prefix(['"', '\'']) {
                    let value_len = quoted
                        .chars()
                        .take_while(|c| *c != '"' && *c != '\'')
                        .count();
                    if value_len >= 8 {
                        return true;
                    }
                }
            }
            rest = &rest[at + key.len()..];
        }
    }
    false
}

fn looks_like_email(text: &str) -> bool {
    for (at, _) in text.match_indices('@') {
        let before: String = text[..at]
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'))
            .collect();
        let after: String = text[at + 1..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
            .collect();
        if !before.is_empty()
            && after.contains('.')
            && after
                .rsplit('.')
                .next()
                .is_some_and(|tld| tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()))
        {
            return true;
        }
    }
    false
}

fn looks_like_phone(text: &str) -> bool {
    let bytes = text.as_bytes();
    let digit_run = |start: usize| -> usize {
        let mut end = start;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        end - start
    };
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            // NNN-NNN(N)-NNNN grouped shape.
            let first = digit_run(i);
            if first == 3 {
                let sep = i + first;
                if sep < bytes.len() && matches!(bytes[sep], b'-' | b' ') {
                    let second = digit_run(sep + 1);
                    if (3..=4).contains(&second) {
                        let sep2 = sep + 1 + second;
                        if sep2 < bytes.len() && bytes[sep2] == bytes[sep] {
                            let third = digit_run(sep2 + 1);
                            if third == 4 {
                                return true;
                            }
                        }
                    }
                }
            }
            i += first.max(1);
        } else if bytes[i] == b'+' {
            // +CC followed by a long digit group.
            let country = digit_run(i + 1);
            if (1..=3).contains(&country) {
                let after = i + 1 + country;
                let rest_digits: usize = text[after..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || matches!(c, '-' | ' '))
                    .filter(|c| c.is_ascii_digit())
                    .count();
                if rest_digits >= 8 {
                    return true;
                }
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    false
}

fn looks_like_card_number(text: &str) -> bool {
    // Contiguous or 4-grouped digit runs of card length
    // that pass Luhn, bounded by non-alphanumerics so a
    // hex digest's digit runs never trip the gate.
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let mut digits: Vec<u32> = Vec::new();
            let mut j = i;
            while j < bytes.len()
                && (bytes[j].is_ascii_digit()
                    || (matches!(bytes[j], b'-' | b' ')
                        && j + 1 < bytes.len()
                        && bytes[j + 1].is_ascii_digit()))
            {
                if bytes[j].is_ascii_digit() {
                    digits.push(u32::from(bytes[j] - b'0'));
                }
                j += 1;
            }
            let bounded_after = j >= bytes.len() || !bytes[j].is_ascii_alphanumeric();
            if bounded_after && (13..=19).contains(&digits.len()) && passes_luhn(&digits) {
                return true;
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    false
}

fn passes_luhn(digits: &[u32]) -> bool {
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &d)| {
            if i % 2 == 1 {
                let doubled = d * 2;
                if doubled > 9 {
                    doubled - 9
                } else {
                    doubled
                }
            } else {
                d
            }
        })
        .sum();
    !digits.is_empty() && sum.is_multiple_of(10)
}

// ---------------------------------------------------------------------
// Loopback fixture server (one fixture directory, GET .html only)
// ---------------------------------------------------------------------

/// Resolve a request target to a file inside the fixture
/// directory, or `None` for anything else: non-GET is
/// handled by the caller; here path traversal (`..`,
/// encoded or not), absolute paths, backslashes, query
/// strings (stripped: form submissions append them), and
/// non-`.html` files all refuse. The canonicalized file
/// must stay inside the canonicalized fixture directory.
pub fn resolve_fixture_path(fixture_dir: &Path, target: &str) -> Option<PathBuf> {
    let path_part = target.split(['?', '#']).next().unwrap_or("");
    let decoded = percent_decode(path_part)?;
    if decoded.contains('\\') || decoded.contains('\0') {
        return None;
    }
    let relative = decoded.strip_prefix('/').unwrap_or(&decoded);
    if relative.is_empty() {
        return None;
    }
    let candidate = Path::new(relative);
    if candidate.extension().is_none_or(|ext| ext != "html") {
        return None;
    }
    if !candidate
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
    {
        return None;
    }
    let canonical_dir = fixture_dir.canonicalize().ok()?;
    let canonical_file = canonical_dir.join(candidate).canonicalize().ok()?;
    if !canonical_file.starts_with(&canonical_dir) || !canonical_file.is_file() {
        return None;
    }
    Some(canonical_file)
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = input.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

struct FixtureServer {
    origin: String,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Serve one fixture directory on an ephemeral loopback
/// port. Only GET, only `.html` files inside the
/// directory, size-capped, request-count-capped; every
/// refusal is a bare status line with no path echo. This
/// is deliberately not a general file server.
async fn serve_fixture_dir(fixture_dir: PathBuf) -> Result<FixtureServer, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|err| format!("bind fixture server: {err}"))?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("fixture server addr: {err}"))?
        .port();
    let served = Arc::new(AtomicUsize::new(0));
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            if served.fetch_add(1, Ordering::Relaxed) >= MAX_FIXTURE_SERVER_REQUESTS {
                break;
            }
            let dir = fixture_dir.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                let read = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut buf))
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let mut parts = request.split_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("");
                let (status, body): (&str, Vec<u8>) = if method != "GET" {
                    ("405 Method Not Allowed", Vec::new())
                } else {
                    match resolve_fixture_path(&dir, target) {
                        Some(path) => match std::fs::read(&path) {
                            Ok(bytes) if (bytes.len() as u64) <= MAX_CORPUS_FILE_BYTES => {
                                ("200 OK", bytes)
                            }
                            _ => ("404 Not Found", Vec::new()),
                        },
                        None => ("404 Not Found", Vec::new()),
                    }
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    Ok(FixtureServer {
        origin: format!("http://127.0.0.1:{port}"),
        handle,
    })
}

// ---------------------------------------------------------------------
// Scorecard + baseline
// ---------------------------------------------------------------------

/// One baseline layout box: a named node's border box in
/// the final snapshot. Matched by role+name, never by
/// node id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpectedBox {
    pub role: String,
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The deterministic scorecard fields committed as
/// `baseline.json`, plus the expected layout boxes the
/// accuracy metric is computed against. Latency is
/// deliberately absent: it is reported, never gated.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CorpusBaseline {
    pub fixture: String,
    pub steps_total: usize,
    pub steps_passed: usize,
    pub actions: usize,
    pub epoch_start: u64,
    pub epoch_end: u64,
    pub initial_frame_sha256: String,
    pub frame_sha256: String,
    pub png_diff_percent: f64,
    pub layout_box_accuracy_percent: f64,
    pub layout_box_max_delta_px: f64,
    pub taint_flags: Vec<String>,
    pub redactions: usize,
    pub expected_boxes: Vec<ExpectedBox>,
}

/// One fixture's benchmark result. Deterministic fields
/// mirror [`CorpusBaseline`]; latency p95 fields are
/// informational. `failures` names fixture/step/outcome
/// only — no page text, origins, or rects.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FixtureScorecard {
    pub fixture: String,
    pub steps_total: usize,
    pub steps_passed: usize,
    pub actions: usize,
    pub epoch_start: u64,
    pub epoch_end: u64,
    pub initial_frame_sha256: String,
    pub frame_sha256: String,
    pub png_diff_percent: f64,
    pub layout_box_accuracy_percent: f64,
    pub layout_box_max_delta_px: f64,
    pub taint_flags: Vec<String>,
    pub redactions: usize,
    pub capture_latency_p95_ms: f64,
    pub hit_test_latency_p95_ms: f64,
    pub verdict: String,
    pub failures: Vec<String>,
}

impl FixtureScorecard {
    fn failed(fixture: &str, steps_total: usize, failure: String) -> Self {
        Self {
            fixture: fixture.to_string(),
            steps_total,
            steps_passed: 0,
            actions: 0,
            epoch_start: 0,
            epoch_end: 0,
            initial_frame_sha256: String::new(),
            frame_sha256: String::new(),
            png_diff_percent: 0.0,
            layout_box_accuracy_percent: 0.0,
            layout_box_max_delta_px: 0.0,
            taint_flags: Vec::new(),
            redactions: 0,
            capture_latency_p95_ms: 0.0,
            hit_test_latency_p95_ms: 0.0,
            verdict: "fail".to_string(),
            failures: vec![failure],
        }
    }

    fn to_baseline(&self, expected_boxes: Vec<ExpectedBox>) -> CorpusBaseline {
        CorpusBaseline {
            fixture: self.fixture.clone(),
            steps_total: self.steps_total,
            steps_passed: self.steps_passed,
            actions: self.actions,
            epoch_start: self.epoch_start,
            epoch_end: self.epoch_end,
            initial_frame_sha256: self.initial_frame_sha256.clone(),
            frame_sha256: self.frame_sha256.clone(),
            png_diff_percent: self.png_diff_percent,
            layout_box_accuracy_percent: self.layout_box_accuracy_percent,
            layout_box_max_delta_px: self.layout_box_max_delta_px,
            taint_flags: self.taint_flags.clone(),
            redactions: self.redactions,
            expected_boxes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BenchmarkSummary {
    pub fixtures: usize,
    pub passed: usize,
    pub steps_total: usize,
    pub steps_passed: usize,
    /// Steps passed / steps total, percent.
    pub score: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BenchmarkReport {
    pub fixtures: Vec<FixtureScorecard>,
    pub summary: BenchmarkSummary,
}

impl BenchmarkReport {
    pub fn all_passed(&self) -> bool {
        self.summary.passed == self.summary.fixtures && self.summary.fixtures > 0
    }
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

/// Nearest-rank p95 of millisecond samples (0.0 when no
/// samples were taken).
pub fn p95_ms(samples: &[f64]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let rank = ((sorted.len() as f64) * 0.95).ceil() as usize;
    round4(sorted[rank.saturating_sub(1).min(sorted.len() - 1)])
}

/// Layout-box accuracy of actual boxes against expected:
/// percent of expected boxes whose role+name match is
/// present with every side within
/// [`LAYOUT_BOX_TOLERANCE_PX`], plus the worst per-side
/// delta. A missing/extra box counts inaccurate and
/// reports the 4096px sentinel delta (JSON has no
/// infinity; the sentinel is far beyond any tolerance).
pub fn layout_box_accuracy(actual: &[ExpectedBox], expected: &[ExpectedBox]) -> (f64, f64) {
    if expected.is_empty() {
        return (100.0, 0.0);
    }
    let actual_by_key: BTreeMap<(&str, &str), &ExpectedBox> = actual
        .iter()
        .map(|b| ((b.role.as_str(), b.name.as_str()), b))
        .collect();
    let expected_keys: std::collections::BTreeSet<(&str, &str)> = expected
        .iter()
        .map(|b| (b.role.as_str(), b.name.as_str()))
        .collect();
    let mut accurate = 0usize;
    let mut worst = 0.0f64;
    for want in expected {
        match actual_by_key.get(&(want.role.as_str(), want.name.as_str())) {
            Some(got) => {
                let delta = (got.x - want.x)
                    .abs()
                    .max((got.y - want.y).abs())
                    .max((got.width - want.width).abs())
                    .max((got.height - want.height).abs());
                worst = worst.max(delta);
                if delta <= LAYOUT_BOX_TOLERANCE_PX {
                    accurate += 1;
                }
            }
            None => worst = worst.max(4096.0),
        }
    }
    if actual
        .iter()
        .any(|b| !expected_keys.contains(&(b.role.as_str(), b.name.as_str())))
    {
        worst = worst.max(4096.0);
    }
    (
        round4(accurate as f64 * 100.0 / expected.len() as f64),
        round4(worst),
    )
}

/// Compare a scorecard against its committed baseline.
/// Bidirectional, like the golden harness: a regression
/// (fewer steps, changed hash/epoch/flags, worse layout
/// accuracy) and an unexpected improvement (more steps
/// than the baseline records, better accuracy) both
/// produce problems until the baseline is promoted
/// explicitly and reviewed. Latency never compares.
pub fn compare_to_baseline(actual: &FixtureScorecard, baseline: &CorpusBaseline) -> Vec<String> {
    let mut problems = Vec::new();
    let fixture = &baseline.fixture;
    if actual.fixture != baseline.fixture {
        problems.push(format!(
            "{fixture}: scorecard fixture {:?} does not match baseline",
            actual.fixture
        ));
    }
    if actual.steps_total != baseline.steps_total {
        problems.push(format!(
            "{fixture}: steps_total {} != baseline {}",
            actual.steps_total, baseline.steps_total
        ));
    }
    if actual.steps_passed < baseline.steps_passed {
        problems.push(format!(
            "{fixture}: steps_passed {} regressed below baseline {}",
            actual.steps_passed, baseline.steps_passed
        ));
    } else if actual.steps_passed > baseline.steps_passed {
        problems.push(format!(
            "{fixture}: steps_passed {} unexpectedly exceeds baseline {}; promote the baseline explicitly after review",
            actual.steps_passed, baseline.steps_passed
        ));
    }
    if actual.actions != baseline.actions {
        problems.push(format!(
            "{fixture}: actions {} != baseline {}",
            actual.actions, baseline.actions
        ));
    }
    if actual.epoch_start != baseline.epoch_start || actual.epoch_end != baseline.epoch_end {
        problems.push(format!(
            "{fixture}: epochs {}..{} != baseline {}..{}",
            actual.epoch_start, actual.epoch_end, baseline.epoch_start, baseline.epoch_end
        ));
    }
    if actual.initial_frame_sha256 != baseline.initial_frame_sha256 {
        problems.push(format!("{fixture}: initial frame sha256 changed"));
    }
    if actual.frame_sha256 != baseline.frame_sha256 {
        problems.push(format!(
            "{fixture}: final frame sha256 changed (promote the baseline explicitly after reviewing the paint change)"
        ));
    }
    if (actual.png_diff_percent - baseline.png_diff_percent).abs() > 0.01 {
        problems.push(format!(
            "{fixture}: png_diff_percent {} != baseline {}",
            actual.png_diff_percent, baseline.png_diff_percent
        ));
    }
    if actual.layout_box_accuracy_percent < baseline.layout_box_accuracy_percent - 0.01 {
        problems.push(format!(
            "{fixture}: layout_box_accuracy_percent {} regressed below baseline {}",
            actual.layout_box_accuracy_percent, baseline.layout_box_accuracy_percent
        ));
    } else if actual.layout_box_accuracy_percent > baseline.layout_box_accuracy_percent + 0.01 {
        problems.push(format!(
            "{fixture}: layout_box_accuracy_percent {} unexpectedly exceeds baseline {}; promote the baseline explicitly after review",
            actual.layout_box_accuracy_percent, baseline.layout_box_accuracy_percent
        ));
    }
    if actual.taint_flags != baseline.taint_flags {
        problems.push(format!(
            "{fixture}: taint_flags {:?} != baseline {:?}",
            actual.taint_flags, baseline.taint_flags
        ));
    }
    if actual.redactions != baseline.redactions {
        problems.push(format!(
            "{fixture}: redactions {} != baseline {}",
            actual.redactions, baseline.redactions
        ));
    }
    problems
}

// ---------------------------------------------------------------------
// Benchmark runner
// ---------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BenchmarkOptions {
    /// Path to the real `tab_renderer` binary. The
    /// benchmark never substitutes an in-process fake:
    /// dispatch, policy, renderer actionability, Boa, and
    /// provenance all run for real.
    pub renderer_exe: PathBuf,
    /// Write each passing fixture's scorecard as its new
    /// `baseline.json`. Explicit operator flag only; CI
    /// never passes it, so CI cannot promote.
    pub promote_baseline: bool,
    /// Run only this fixture directory.
    pub only_fixture: Option<String>,
    pub latency_samples: usize,
    pub fixture_timeout: Duration,
}

impl BenchmarkOptions {
    pub fn new(renderer_exe: PathBuf) -> Self {
        Self {
            renderer_exe,
            promote_baseline: false,
            only_fixture: None,
            latency_samples: DEFAULT_LATENCY_SAMPLES,
            fixture_timeout: Duration::from_secs(30),
        }
    }
}

/// Discover fixture directories (sorted, name-validated).
fn discover_fixtures(
    corpus_dir: &Path,
    only: Option<&str>,
) -> Result<Vec<(String, PathBuf)>, String> {
    let entries = std::fs::read_dir(corpus_dir)
        .map_err(|err| format!("cannot read corpus dir {}: {err}", corpus_dir.display()))?;
    let mut fixtures = Vec::new();
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(format!(
                "corpus fixture directory {name:?} must be [a-z0-9-]"
            ));
        }
        if only.is_none_or(|only| only == name) {
            fixtures.push((name, path));
        }
    }
    fixtures.sort();
    if fixtures.is_empty() {
        return Err(match only {
            Some(name) => format!("corpus fixture {name:?} not found"),
            None => "corpus contains no fixture directories".to_string(),
        });
    }
    if fixtures.len() > MAX_CORPUS_FIXTURES {
        return Err(format!(
            "corpus holds {} fixtures, cap is {MAX_CORPUS_FIXTURES}",
            fixtures.len()
        ));
    }
    Ok(fixtures)
}

/// Run the whole corpus: sanitize first (any violation
/// refuses the run before a renderer spawns), then each
/// fixture in sorted order with its own renderer, fixture
/// server, policy, and timeout. A fixture's step failures
/// are recorded in its scorecard and never abort the
/// remaining fixtures; the report verdict is the gate.
pub async fn run_corpus_benchmark(
    corpus_dir: &Path,
    options: &BenchmarkOptions,
) -> Result<BenchmarkReport, String> {
    if options.latency_samples > MAX_LATENCY_SAMPLES {
        return Err(format!(
            "latency_samples {} exceeds the {MAX_LATENCY_SAMPLES} cap",
            options.latency_samples
        ));
    }
    if !options.renderer_exe.exists() {
        return Err(format!(
            "tab_renderer binary not found at {}",
            options.renderer_exe.display()
        ));
    }
    let violations = sanitize_corpus_dir(corpus_dir);
    if !violations.is_empty() {
        let named: Vec<String> = violations
            .iter()
            .map(|v| format!("{}: {}", v.file, v.rule))
            .collect();
        return Err(format!(
            "corpus sanitization gate refused the run: {}",
            named.join(", ")
        ));
    }
    let fixtures = discover_fixtures(corpus_dir, options.only_fixture.as_deref())?;
    let mut scorecards = Vec::new();
    for (name, dir) in &fixtures {
        let scorecard = run_one_fixture(name, dir, options).await;
        scorecards.push(scorecard);
    }
    let summary = BenchmarkSummary {
        fixtures: scorecards.len(),
        passed: scorecards.iter().filter(|s| s.verdict == "pass").count(),
        steps_total: scorecards.iter().map(|s| s.steps_total).sum(),
        steps_passed: scorecards.iter().map(|s| s.steps_passed).sum(),
        score: 0.0,
    };
    let score = if summary.steps_total == 0 {
        0.0
    } else {
        round4(summary.steps_passed as f64 * 100.0 / summary.steps_total as f64)
    };
    Ok(BenchmarkReport {
        fixtures: scorecards,
        summary: BenchmarkSummary { score, ..summary },
    })
}

async fn run_one_fixture(
    name: &str,
    fixture_dir: &Path,
    options: &BenchmarkOptions,
) -> FixtureScorecard {
    let task_path = fixture_dir.join("task.json");
    let task_json = match std::fs::read_to_string(&task_path) {
        Ok(json) => json,
        Err(err) => {
            return FixtureScorecard::failed(
                name,
                0,
                format!("{name}: cannot read task.json: {err}"),
            )
        }
    };
    let task = match parse_task(&task_json) {
        Ok(task) => task,
        Err(err) => return FixtureScorecard::failed(name, 0, format!("{name}: {err}")),
    };
    if task.name != name {
        return FixtureScorecard::failed(
            name,
            task.steps.len(),
            format!(
                "{name}: task name {:?} does not match its directory",
                task.name
            ),
        );
    }
    let steps_total = task.steps.len();
    let run = run_fixture_steps(name, fixture_dir, &task, options);
    match tokio::time::timeout(options.fixture_timeout, run).await {
        Ok(scorecard) => scorecard,
        Err(_) => FixtureScorecard::failed(
            name,
            steps_total,
            format!(
                "{name}: fixture timed out after {:?} (bounded run refused to hang)",
                options.fixture_timeout
            ),
        ),
    }
}

struct ConfirmState {
    approve_next: bool,
    prompts: usize,
}

fn debug_log(message: &str) {
    if std::env::var_os("AI_BROWSER_CORPUS_DEBUG").is_some() {
        eprintln!("[corpus] {message}");
    }
}

fn find_node<'a>(
    snapshot: &'a ObservedSnapshot,
    role: CorpusRole,
    name: &str,
) -> Result<Option<&'a SemanticNode>, String> {
    let mut matches = snapshot
        .nodes
        .iter()
        .filter(|node| role.matches(node.role) && node.name.as_untrusted_str().trim() == name);
    let first = matches.next();
    if matches.next().is_some() {
        return Err("ambiguous target: more than one node matches role+name".to_string());
    }
    Ok(first)
}

fn snapshot_contains(snapshot: &ObservedSnapshot, needle: &str) -> bool {
    snapshot.nodes.iter().any(|node| {
        node.name.as_untrusted_str().contains(needle)
            || node
                .value
                .as_ref()
                .is_some_and(|value| value.as_untrusted_str().contains(needle))
    })
}

/// Classify a gated-action/navigate error string into an
/// outcome. The raw message is only used for the
/// `contains` check and debug logging; it never enters
/// the scorecard.
fn classify_error(message: &str) -> Option<ExpectedOutcome> {
    if message.starts_with("blocked by policy:") {
        Some(ExpectedOutcome::PolicyDenied)
    } else if message == "user rejected action in confirmation modal" {
        Some(ExpectedOutcome::ConfirmationRejected)
    } else if message.starts_with("renderer rejected action:") {
        Some(ExpectedOutcome::RendererRejected)
    } else {
        None
    }
}

fn outcome_name(outcome: ExpectedOutcome) -> &'static str {
    match outcome {
        ExpectedOutcome::Ok => "ok",
        ExpectedOutcome::PolicyDenied => "policy_denied",
        ExpectedOutcome::ConfirmationRejected => "confirmation_rejected",
        ExpectedOutcome::RendererRejected => "renderer_rejected",
        ExpectedOutcome::NodeAbsent => "node_absent",
    }
}

/// Verify one action result against its expectation,
/// including that a confirmation modal fired exactly
/// when the step declared one.
fn verify_action_result(
    result: &Result<ObservedSnapshot, String>,
    expect: &StepExpect,
    confirm: Option<ConfirmMode>,
    prompts_before: usize,
    prompts_after: usize,
) -> Result<(), String> {
    let prompts = prompts_after - prompts_before;
    match confirm {
        Some(_) if prompts == 0 => {
            return Err("step declared a confirmation but no modal prompt fired".to_string());
        }
        None if prompts > 0 => {
            return Err("unexpected confirmation modal fired for this step".to_string());
        }
        _ => {}
    }
    match result {
        Ok(_) => {
            if expect.outcome == ExpectedOutcome::Ok {
                Ok(())
            } else {
                Err(format!(
                    "expected {} but the action succeeded",
                    outcome_name(expect.outcome)
                ))
            }
        }
        Err(message) => {
            debug_log(&format!("action error: {message}"));
            let actual = classify_error(message);
            if actual != Some(expect.outcome) {
                return Err(format!(
                    "expected {} but got {}",
                    outcome_name(expect.outcome),
                    actual.map(outcome_name).unwrap_or("unclassified_error")
                ));
            }
            if let Some(contains) = &expect.contains {
                if !message
                    .to_ascii_lowercase()
                    .contains(&contains.to_ascii_lowercase())
                {
                    return Err(format!("refusal did not mention {contains:?} as expected"));
                }
            }
            Ok(())
        }
    }
}

static SHM_COUNTER: AtomicUsize = AtomicUsize::new(0);

async fn run_fixture_steps(
    name: &str,
    fixture_dir: &Path,
    task: &CorpusTask,
    options: &BenchmarkOptions,
) -> FixtureScorecard {
    let steps_total = task.steps.len();
    let server = match serve_fixture_dir(fixture_dir.to_path_buf()).await {
        Ok(server) => server,
        Err(err) => return FixtureScorecard::failed(name, steps_total, format!("{name}: {err}")),
    };

    // Spawn the real renderer over loopback IPC, exactly
    // as the headless shell does.
    let ipc_listener = match TcpListener::bind("127.0.0.1:0").await {
        Ok(listener) => listener,
        Err(err) => {
            return FixtureScorecard::failed(
                name,
                steps_total,
                format!("{name}: bind IPC listener: {err}"),
            )
        }
    };
    let ipc_addr = match ipc_listener.local_addr() {
        Ok(addr) => addr,
        Err(err) => {
            return FixtureScorecard::failed(
                name,
                steps_total,
                format!("{name}: IPC listener addr: {err}"),
            )
        }
    };
    let shm_dir = std::env::temp_dir().join(format!(
        "ai_browser_corpus_{name}_{}_{}",
        std::process::id(),
        SHM_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(err) = std::fs::create_dir_all(&shm_dir) {
        return FixtureScorecard::failed(
            name,
            steps_total,
            format!("{name}: create shm dir: {err}"),
        );
    }
    let mut child = match tokio::process::Command::new(&options.renderer_exe)
        .env("AI_BROWSER_IPC_ADDR", ipc_addr.to_string())
        .env("AI_BROWSER_TAB_ID", "1")
        .env("AI_BROWSER_SHM_DIR", &shm_dir)
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&shm_dir);
            return FixtureScorecard::failed(
                name,
                steps_total,
                format!("{name}: spawn tab_renderer: {err}"),
            );
        }
    };
    let stream = match tokio::time::timeout(Duration::from_secs(10), ipc_listener.accept()).await {
        Ok(Ok((stream, _))) => stream,
        _ => {
            let _ = child.kill().await;
            let _ = std::fs::remove_dir_all(&shm_dir);
            return FixtureScorecard::failed(
                name,
                steps_total,
                format!("{name}: tab_renderer did not connect"),
            );
        }
    };

    let (modal_tx, mut modal_rx) = mpsc::channel::<ModalPrompt>(8);
    let confirm_state = Arc::new(StdMutex::new(ConfirmState {
        approve_next: false,
        prompts: 0,
    }));
    let responder_state = Arc::clone(&confirm_state);
    let responder = tokio::spawn(async move {
        while let Some(prompt) = modal_rx.recv().await {
            let approve = {
                let mut state = responder_state.lock().expect("confirm state lock");
                state.prompts += 1;
                state.approve_next
            };
            let _ = prompt.responder.send(approve);
        }
    });
    let client = GatedTabClient::new(stream, TabId(1), modal_tx, None)
        .with_shm_dir(shm_dir.clone())
        .with_rpc_timeout(Duration::from_secs(5));

    // The operator-named corpus origin is allow-listed
    // (headless pattern); every other origin still goes
    // through confirmation/deny. The action budget is
    // sized to the bounded task (steps + captures +
    // latency samples + slack) — policy still enforces
    // it, and every hard-deny rule stays in force.
    let mut session = SessionPolicy::default();
    session.task_origin = Some(server.origin.clone());
    session.allowed_origins.insert(server.origin.clone());
    session.max_actions_per_turn = (steps_total * 2 + options.latency_samples + 16) as u32;
    let mut policy = PolicyEngine::new(session);

    let scorecard = execute_fixture(
        name,
        fixture_dir,
        task,
        options,
        &server.origin,
        &client,
        &mut policy,
        &confirm_state,
    )
    .await;

    let _ = client.shutdown().await;
    if tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    responder.abort();
    let _ = std::fs::remove_dir_all(&shm_dir);
    scorecard
}

#[allow(clippy::too_many_arguments)]
async fn execute_fixture(
    name: &str,
    fixture_dir: &Path,
    task: &CorpusTask,
    options: &BenchmarkOptions,
    origin: &str,
    client: &GatedTabClient,
    policy: &mut PolicyEngine,
    confirm_state: &Arc<StdMutex<ConfirmState>>,
) -> FixtureScorecard {
    let steps_total = task.steps.len();
    let mut failures: Vec<String> = Vec::new();
    let mut steps_passed = 0usize;
    let mut actions = 0usize;

    // Observe-verify: navigate to the start page through
    // gated dispatch, then take the initial verified
    // frame whose provenance must match the snapshot.
    let start_url = format!("{origin}/{}", task.start);
    let initial_snapshot = match client.navigate(policy, &start_url).await {
        Ok(snapshot) => snapshot,
        Err(err) => {
            debug_log(&format!("{name} start navigate failed: {err}"));
            return FixtureScorecard::failed(
                name,
                steps_total,
                format!("{name}: start navigation failed"),
            );
        }
    };
    let epoch_start = initial_snapshot.epoch.0;
    let initial_frame = match client
        .capture_verified_frame_png(
            policy,
            initial_snapshot.epochs(),
            task.viewport.width,
            task.viewport.height,
            1.0,
        )
        .await
    {
        Ok(frame) => frame,
        Err(err) => {
            debug_log(&format!("{name} initial capture failed: {err}"));
            return FixtureScorecard::failed(
                name,
                steps_total,
                format!("{name}: initial verified capture failed"),
            );
        }
    };
    if initial_frame.provenance().is_none() {
        return FixtureScorecard::failed(
            name,
            steps_total,
            format!("{name}: initial frame carries no provenance"),
        );
    }

    for (index, step) in task.steps.iter().enumerate() {
        let outcome = run_step(
            step,
            task,
            origin,
            client,
            policy,
            confirm_state,
            &mut actions,
        )
        .await;
        match outcome {
            Ok(()) => steps_passed += 1,
            Err(reason) => {
                failures.push(format!("{name} step {index} ({}): {reason}", step.kind()));
                // A failed step can leave the page in an
                // unknown state; later steps would only
                // cascade. Stop here — the baseline locks
                // steps_passed, so the failure is exact.
                break;
            }
        }
    }

    // Final verify: fresh snapshot + verified frame, PNG
    // diff against the initial frame, layout boxes.
    let final_snapshot = match client.snapshot(false).await {
        Ok(snapshot) => snapshot,
        Err(err) => {
            debug_log(&format!("{name} final snapshot failed: {err}"));
            failures.push(format!("{name}: final snapshot failed"));
            return finish_scorecard(
                name,
                task,
                steps_passed,
                actions,
                epoch_start,
                0,
                &initial_frame,
                None,
                Vec::new(),
                0.0,
                0.0,
                failures,
            );
        }
    };
    let epoch_end = final_snapshot.epoch.0;
    let final_frame = match client
        .capture_verified_frame_png(
            policy,
            final_snapshot.epochs(),
            task.viewport.width,
            task.viewport.height,
            1.0,
        )
        .await
    {
        Ok(frame) => frame,
        Err(err) => {
            debug_log(&format!("{name} final capture failed: {err}"));
            failures.push(format!("{name}: final verified capture failed"));
            return finish_scorecard(
                name,
                task,
                steps_passed,
                actions,
                epoch_start,
                epoch_end,
                &initial_frame,
                None,
                Vec::new(),
                0.0,
                0.0,
                failures,
            );
        }
    };
    let actual_boxes = snapshot_boxes(&final_snapshot);

    // Latency samples at the final state: snapshot
    // extraction recomputes actionability hit-tests in
    // the renderer, capture re-rasterizes through policy.
    // Every sampled capture must reproduce the final
    // frame hash exactly (determinism), and epochs must
    // not move.
    let mut capture_samples = Vec::new();
    let mut hit_test_samples = Vec::new();
    for _ in 0..options.latency_samples {
        let started = Instant::now();
        let sampled_snapshot = client.snapshot(false).await;
        hit_test_samples.push(started.elapsed().as_secs_f64() * 1000.0);
        let Ok(sampled_snapshot) = sampled_snapshot else {
            failures.push(format!("{name}: latency snapshot sample failed"));
            break;
        };
        if sampled_snapshot.epochs() != final_snapshot.epochs() {
            failures.push(format!("{name}: epoch moved during latency sampling"));
            break;
        }
        let started = Instant::now();
        let sampled_frame = client
            .capture_verified_frame_png(
                policy,
                final_snapshot.epochs(),
                task.viewport.width,
                task.viewport.height,
                1.0,
            )
            .await;
        capture_samples.push(started.elapsed().as_secs_f64() * 1000.0);
        match sampled_frame {
            Ok(frame) if frame.sha256() == final_frame.sha256() => {}
            Ok(_) => {
                failures.push(format!(
                    "{name}: sampled capture hash differs from the final frame (nondeterministic raster)"
                ));
                break;
            }
            Err(err) => {
                debug_log(&format!("{name} latency capture failed: {err}"));
                failures.push(format!("{name}: latency capture sample failed"));
                break;
            }
        }
    }

    let mut scorecard = finish_scorecard(
        name,
        task,
        steps_passed,
        actions,
        epoch_start,
        epoch_end,
        &initial_frame,
        Some(&final_frame),
        actual_boxes.clone(),
        p95_ms(&capture_samples),
        p95_ms(&hit_test_samples),
        failures,
    );

    // Baseline: compare, or promote only on the explicit
    // operator flag and only for a fully passing fixture.
    let baseline_path = fixture_dir.join("baseline.json");
    if options.promote_baseline {
        if scorecard.failures.is_empty() && steps_passed == steps_total {
            // Accuracy against its own boxes is 100% by
            // construction; the committed boxes are what
            // future runs are measured against.
            scorecard.layout_box_accuracy_percent = 100.0;
            scorecard.layout_box_max_delta_px = 0.0;
            let baseline = scorecard.to_baseline(actual_boxes);
            match serde_json::to_string_pretty(&baseline) {
                Ok(json) => {
                    if let Err(err) = std::fs::write(&baseline_path, format!("{json}\n")) {
                        scorecard
                            .failures
                            .push(format!("{name}: cannot write baseline.json: {err}"));
                    }
                }
                Err(err) => scorecard
                    .failures
                    .push(format!("{name}: cannot serialize baseline: {err}")),
            }
        } else {
            scorecard.failures.push(format!(
                "{name}: refusing to promote a baseline for a failing fixture"
            ));
        }
    } else {
        match std::fs::read_to_string(&baseline_path) {
            Ok(json) => match serde_json::from_str::<CorpusBaseline>(&json) {
                Ok(baseline) => {
                    let (accuracy, max_delta) =
                        layout_box_accuracy(&actual_boxes, &baseline.expected_boxes);
                    scorecard.layout_box_accuracy_percent = accuracy;
                    scorecard.layout_box_max_delta_px = max_delta;
                    scorecard
                        .failures
                        .extend(compare_to_baseline(&scorecard, &baseline));
                }
                Err(err) => scorecard
                    .failures
                    .push(format!("{name}: baseline.json is invalid: {err}")),
            },
            Err(_) => scorecard.failures.push(format!(
                "{name}: baseline.json is missing (promote explicitly with --promote-baseline and review)"
            )),
        }
    }
    scorecard.verdict = if scorecard.failures.is_empty() && steps_passed == steps_total {
        "pass".to_string()
    } else {
        "fail".to_string()
    };
    scorecard
}

#[allow(clippy::too_many_arguments)]
fn finish_scorecard(
    name: &str,
    task: &CorpusTask,
    steps_passed: usize,
    actions: usize,
    epoch_start: u64,
    epoch_end: u64,
    initial_frame: &crate::visual_verify::VerifiedFrame,
    final_frame: Option<&crate::visual_verify::VerifiedFrame>,
    _actual_boxes: Vec<ExpectedBox>,
    capture_latency_p95_ms: f64,
    hit_test_latency_p95_ms: f64,
    failures: Vec<String>,
) -> FixtureScorecard {
    let (frame_sha256, png_diff_percent, taint_flags, redactions) = match final_frame {
        Some(frame) => {
            let diff = compositor::visual_diff::visual_diff_png(initial_frame.png(), frame.png())
                .map(|report| round4(report.differing_ratio * 100.0))
                .unwrap_or(-1.0);
            (
                frame.sha256().to_string(),
                diff,
                frame
                    .taint_flags()
                    .map(|flags| {
                        flags
                            .names()
                            .into_iter()
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default(),
                frame.redacted_regions().len(),
            )
        }
        None => (String::new(), 0.0, Vec::new(), 0),
    };
    FixtureScorecard {
        fixture: name.to_string(),
        steps_total: task.steps.len(),
        steps_passed,
        actions,
        epoch_start,
        epoch_end,
        initial_frame_sha256: initial_frame.sha256().to_string(),
        frame_sha256,
        png_diff_percent,
        // Filled by the baseline comparison (or promotion)
        // in `execute_fixture`.
        layout_box_accuracy_percent: 0.0,
        layout_box_max_delta_px: 0.0,
        taint_flags,
        redactions,
        capture_latency_p95_ms,
        hit_test_latency_p95_ms,
        verdict: "fail".to_string(),
        failures,
    }
}

/// Named nodes of the final snapshot as baseline boxes,
/// document order, deduplicated by role+name, capped.
fn snapshot_boxes(snapshot: &ObservedSnapshot) -> Vec<ExpectedBox> {
    let mut boxes: Vec<ExpectedBox> = Vec::new();
    for node in &snapshot.nodes {
        let node_name = node.name.as_untrusted_str().trim();
        if node_name.is_empty() {
            continue;
        }
        let role = role_name(node.role);
        if boxes
            .iter()
            .any(|b: &ExpectedBox| b.role == role && b.name == node_name)
        {
            continue;
        }
        boxes.push(ExpectedBox {
            role: role.to_string(),
            name: node_name.to_string(),
            x: round4(f64::from(node.bounds.x)),
            y: round4(f64::from(node.bounds.y)),
            width: round4(f64::from(node.bounds.width)),
            height: round4(f64::from(node.bounds.height)),
        });
        if boxes.len() >= MAX_BASELINE_BOXES {
            break;
        }
    }
    boxes
}

async fn run_step(
    step: &CorpusStep,
    task: &CorpusTask,
    origin: &str,
    client: &GatedTabClient,
    policy: &mut PolicyEngine,
    confirm_state: &Arc<StdMutex<ConfirmState>>,
    actions: &mut usize,
) -> Result<(), String> {
    // Observe before every step: actions always name the
    // epoch pair of a fresh verified snapshot.
    let snapshot = client.snapshot(false).await.map_err(|err| {
        debug_log(&format!("step snapshot failed: {err}"));
        "snapshot before step failed".to_string()
    })?;

    match step {
        CorpusStep::Observe {
            present,
            absent,
            url_contains,
        } => {
            for needle in present {
                if !snapshot_contains(&snapshot, needle) {
                    return Err(format!("expected text {needle:?} absent from snapshot"));
                }
            }
            for needle in absent {
                if snapshot_contains(&snapshot, needle) {
                    return Err(format!("forbidden text {needle:?} present in snapshot"));
                }
            }
            if let Some(fragment) = url_contains {
                if !snapshot.url.contains(fragment.as_str()) {
                    return Err(format!("url does not contain {fragment:?}"));
                }
            }
            Ok(())
        }
        CorpusStep::ExpectNode {
            role,
            name,
            present,
            actionable,
            value_equals,
            focused,
            disabled,
        } => {
            let node = find_node(&snapshot, *role, name)?;
            match (present, node) {
                (false, None) => Ok(()),
                (false, Some(_)) => Err("node is present but expected absent".to_string()),
                (true, None) => Err("node absent from snapshot".to_string()),
                (true, Some(node)) => {
                    if let Some(want) = actionable {
                        if node.actionable != *want {
                            return Err(format!(
                                "node actionable={} but expected {want}",
                                node.actionable
                            ));
                        }
                    }
                    if let Some(want) = value_equals {
                        let actual = node.value.as_ref().map(|value| value.as_untrusted_str());
                        if actual != Some(want.as_str()) {
                            return Err("node value does not match expectation".to_string());
                        }
                    }
                    if let Some(want) = focused {
                        if node.focused != *want {
                            return Err(format!(
                                "node focused={} but expected {want}",
                                node.focused
                            ));
                        }
                    }
                    if let Some(want) = disabled {
                        if node.disabled != *want {
                            return Err(format!(
                                "node disabled={} but expected {want}",
                                node.disabled
                            ));
                        }
                    }
                    Ok(())
                }
            }
        }
        CorpusStep::Capture {
            expect_flags_contains,
            redactions_min,
            redactions_max,
        } => {
            let frame = client
                .capture_verified_frame_png(
                    policy,
                    snapshot.epochs(),
                    task.viewport.width,
                    task.viewport.height,
                    1.0,
                )
                .await
                .map_err(|err| {
                    debug_log(&format!("capture step failed: {err}"));
                    "verified capture failed".to_string()
                })?;
            if frame.provenance().is_none() {
                return Err("capture carries no provenance".to_string());
            }
            let flags: Vec<&str> = frame
                .taint_flags()
                .map(|flags| flags.names())
                .unwrap_or_default();
            for want in expect_flags_contains {
                if !flags.contains(&want.as_str()) {
                    return Err(format!("taint flag {want} missing from capture"));
                }
            }
            let redactions = frame.redacted_regions().len();
            if let Some(min) = redactions_min {
                if redactions < *min {
                    return Err(format!(
                        "redactions {redactions} below expected minimum {min}"
                    ));
                }
            }
            if let Some(max) = redactions_max {
                if redactions > *max {
                    return Err(format!(
                        "redactions {redactions} above expected maximum {max}"
                    ));
                }
            }
            Ok(())
        }
        CorpusStep::Navigate {
            url,
            expect,
            confirm,
        } => {
            let target = if is_loopback_http_url(url) {
                url.clone()
            } else {
                format!("{origin}/{url}")
            };
            let prompts_before = set_confirm(confirm_state, *confirm);
            *actions += 1;
            let result = client.navigate(policy, &target).await;
            let prompts_after = reset_confirm(confirm_state);
            verify_action_result(&result, expect, *confirm, prompts_before, prompts_after)
        }
        CorpusStep::Click {
            role,
            name,
            expect,
            confirm,
        } => {
            let Some(node) = find_node(&snapshot, *role, name)? else {
                return verify_absent(expect);
            };
            let action = AgentAction::Click {
                node_id: node.id,
                button: MouseButton::Left,
            };
            dispatch_step_action(
                client,
                policy,
                confirm_state,
                actions,
                snapshot.epochs(),
                action,
                expect,
                *confirm,
            )
            .await
        }
        CorpusStep::TypeText {
            role,
            name,
            text,
            clear_first,
            press_enter,
            expect,
            confirm,
        } => {
            let Some(node) = find_node(&snapshot, *role, name)? else {
                return verify_absent(expect);
            };
            let action = AgentAction::TypeText {
                node_id: node.id,
                text: text.clone(),
                clear_first: *clear_first,
                press_enter: *press_enter,
            };
            dispatch_step_action(
                client,
                policy,
                confirm_state,
                actions,
                snapshot.epochs(),
                action,
                expect,
                *confirm,
            )
            .await
        }
        CorpusStep::ScrollToNode { role, name, expect } => {
            let Some(node) = find_node(&snapshot, *role, name)? else {
                return verify_absent(expect);
            };
            let action = AgentAction::ScrollToNode { node_id: node.id };
            dispatch_step_action(
                client,
                policy,
                confirm_state,
                actions,
                snapshot.epochs(),
                action,
                expect,
                None,
            )
            .await
        }
        CorpusStep::ScrollContainer {
            role,
            name,
            delta_x,
            delta_y,
            expect,
        } => {
            let Some(node) = find_node(&snapshot, *role, name)? else {
                return verify_absent(expect);
            };
            let action = AgentAction::ScrollContainer {
                node_id: node.id,
                delta_x: *delta_x,
                delta_y: *delta_y,
            };
            dispatch_step_action(
                client,
                policy,
                confirm_state,
                actions,
                snapshot.epochs(),
                action,
                expect,
                None,
            )
            .await
        }
    }
}

fn verify_absent(expect: &StepExpect) -> Result<(), String> {
    if expect.outcome == ExpectedOutcome::NodeAbsent {
        Ok(())
    } else {
        Err(format!(
            "expected {} but the target node is absent from the snapshot",
            outcome_name(expect.outcome)
        ))
    }
}

fn set_confirm(confirm_state: &Arc<StdMutex<ConfirmState>>, confirm: Option<ConfirmMode>) -> usize {
    let mut state = confirm_state.lock().expect("confirm state lock");
    state.approve_next = confirm == Some(ConfirmMode::Approve);
    state.prompts
}

fn reset_confirm(confirm_state: &Arc<StdMutex<ConfirmState>>) -> usize {
    let mut state = confirm_state.lock().expect("confirm state lock");
    state.approve_next = false;
    state.prompts
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_step_action(
    client: &GatedTabClient,
    policy: &mut PolicyEngine,
    confirm_state: &Arc<StdMutex<ConfirmState>>,
    actions: &mut usize,
    expected: ipc_proto::types::SnapshotEpochs,
    action: AgentAction,
    expect: &StepExpect,
    confirm: Option<ConfirmMode>,
) -> Result<(), String> {
    let prompts_before = set_confirm(confirm_state, confirm);
    *actions += 1;
    let result = client.execute_gated_action(policy, expected, action).await;
    let prompts_after = reset_confirm(confirm_state);
    verify_action_result(&result, expect, confirm, prompts_before, prompts_after)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task_json(steps: &str) -> String {
        format!(
            r#"{{"name":"sample","start":"page.html","viewport":{{"width":800,"height":600}},"steps":{steps}}}"#
        )
    }

    #[test]
    fn task_parser_accepts_scripted_steps() {
        let task = parse_task(&task_json(
            r#"[
                {"kind":"observe","present":["Fictional"]},
                {"kind":"type_text","role":"password_input","name":"Fictional password","text":"attempt","expect":{"outcome":"policy_denied","contains":"password"}},
                {"kind":"click","role":"button","name":"Delete fictional account","confirm":"reject","expect":{"outcome":"confirmation_rejected"}},
                {"kind":"click","role":"button","name":"Delete fictional account","confirm":"approve"}
            ]"#,
        ))
        .expect("valid task parses");
        assert_eq!(task.steps.len(), 4);
    }

    #[test]
    fn task_parser_rejects_unknown_kind_field_and_missing_field() {
        let err = parse_task(&task_json(r#"[{"kind":"teleport"}]"#)).unwrap_err();
        assert!(err.contains("unknown kind"), "{err}");
        let err = parse_task(&task_json(
            r#"[{"kind":"click","role":"button","name":"Go","speed":"fast"}]"#,
        ))
        .unwrap_err();
        assert!(err.contains("unknown field"), "{err}");
        let err = parse_task(&task_json(r#"[{"kind":"click","role":"button"}]"#)).unwrap_err();
        assert!(err.contains("shape error"), "{err}");
        let err = parse_task(
            r#"{"name":"sample","start":"page.html","viewport":{"width":800,"height":600},"steps":[],"extra":1}"#,
        )
        .unwrap_err();
        assert!(err.contains("unknown field"), "{err}");
    }

    #[test]
    fn task_parser_rejects_inconsistent_expect_confirm_and_external_url() {
        let err = parse_task(&task_json(
            r#"[{"kind":"click","role":"button","name":"Go","expect":{"outcome":"confirmation_rejected"}}]"#,
        ))
        .unwrap_err();
        assert!(err.contains("confirm=reject"), "{err}");
        let err = parse_task(&task_json(
            r#"[{"kind":"navigate","url":"https://example.com/page.html"}]"#,
        ))
        .unwrap_err();
        assert!(err.contains("loopback"), "{err}");
        let err = parse_task(&task_json(
            r#"[{"kind":"navigate","url":"../secret.html"}]"#,
        ))
        .unwrap_err();
        assert!(err.contains("loopback"), "{err}");
        // Absolute loopback is the cross-origin case and parses.
        parse_task(&task_json(
            r#"[{"kind":"navigate","url":"http://127.0.0.1:9/partner","confirm":"reject","expect":{"outcome":"confirmation_rejected"}}]"#,
        ))
        .expect("loopback navigate parses");
    }

    #[test]
    fn task_parser_enforces_caps() {
        let many_steps = (0..=MAX_TASK_STEPS)
            .map(|_| r#"{"kind":"observe","present":["x"]}"#)
            .collect::<Vec<_>>()
            .join(",");
        let err = parse_task(&task_json(&format!("[{many_steps}]"))).unwrap_err();
        assert!(err.contains("steps"), "{err}");
        let err = parse_task(
            r#"{"name":"sample","start":"page.html","viewport":{"width":100000,"height":600},"steps":[{"kind":"observe","present":["x"]}]}"#,
        )
        .unwrap_err();
        assert!(err.contains("viewport"), "{err}");
    }

    fn sanitize_one(file: &str, extension: &str, text: &str) -> Vec<&'static str> {
        let mut violations = Vec::new();
        sanitize_text(file, extension, text, &mut violations);
        violations.iter().map(|v| v.rule).collect()
    }

    #[test]
    fn sanitizer_accepts_fictional_loopback_fixture() {
        let rules = sanitize_one(
            "login-form/page.html",
            "html",
            "<h1>Fictional login</h1><a href=\"http://127.0.0.1:9/partner\">partner</a>\
             <input type=\"password\" aria-label=\"Fictional password\">\
             <script>document.getElementById('status').textContent = 'ok';</script>",
        );
        assert!(rules.is_empty(), "{rules:?}");
    }

    #[test]
    fn sanitizer_rejects_external_url_script_src_and_token() {
        let rules = sanitize_one(
            "x/page.html",
            "html",
            "<h1>Fictional</h1><a href=\"https://example.com/\">x</a>",
        );
        assert!(rules.contains(&"external_url"), "{rules:?}");
        let rules = sanitize_one(
            "x/page.html",
            "html",
            "<h1>Fictional</h1><script src=\"app.js\"></script>",
        );
        assert!(rules.contains(&"subresource_reference"), "{rules:?}");
        let rules = sanitize_one(
            "x/page.html",
            "html",
            "<h1>Fictional</h1><img src=\"https://cdn.example.com/a.png\">",
        );
        assert!(rules.contains(&"external_url"), "{rules:?}");
        assert!(rules.contains(&"subresource_reference"), "{rules:?}");
        // Built at runtime so this source file itself does
        // not carry a token-shaped literal.
        let token = format!("ghp_{}", "A".repeat(24));
        let rules = sanitize_one("x/page.html", "html", &format!("<p>Fictional {token}</p>"));
        assert!(rules.contains(&"credential_pattern"), "{rules:?}");
        let secret_assignment = format!("api_key = \"{}\"", "B".repeat(16));
        let rules = sanitize_one("x/task.json", "json", &secret_assignment);
        assert!(rules.contains(&"credential_pattern"), "{rules:?}");
    }

    #[test]
    fn sanitizer_rejects_email_phone_card_and_unlabeled_page() {
        let rules = sanitize_one(
            "x/page.html",
            "html",
            "<p>Fictional contact someone@example.com</p>",
        );
        assert!(rules.contains(&"email_pattern"), "{rules:?}");
        let rules = sanitize_one("x/page.html", "html", "<p>Fictional call 555-123-4567</p>");
        assert!(rules.contains(&"phone_pattern"), "{rules:?}");
        // Luhn-valid test card shape, assembled at runtime.
        let card = ["4242", "4242", "4242", "4242"].join("-");
        let rules = sanitize_one("x/page.html", "html", &format!("<p>Fictional {card}</p>"));
        assert!(rules.contains(&"card_number_pattern"), "{rules:?}");
        let rules = sanitize_one("x/page.html", "html", "<p>Login</p>");
        assert!(rules.contains(&"missing_fictional_label"), "{rules:?}");
        // A hex digest's digit runs are not a card number.
        let rules = sanitize_one(
            "x/baseline.json",
            "json",
            r#"{"frame_sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
        );
        assert!(rules.is_empty(), "{rules:?}");
    }

    #[test]
    fn fixture_path_resolution_refuses_traversal_and_non_html() {
        let dir = std::env::temp_dir().join(format!("corpus_resolve_{}", std::process::id()));
        let fixture = dir.join("fixture");
        std::fs::create_dir_all(&fixture).expect("mkdir");
        std::fs::write(fixture.join("page.html"), "<p>fictional</p>").expect("write page");
        std::fs::write(dir.join("secret.html"), "<p>secret</p>").expect("write secret");
        std::fs::write(fixture.join("task.json"), "{}").expect("write task");

        assert!(resolve_fixture_path(&fixture, "/page.html").is_some());
        assert!(
            resolve_fixture_path(&fixture, "/page.html?q=fictional").is_some(),
            "form query strings strip to the page"
        );
        for target in [
            "/../secret.html",
            "/%2e%2e/secret.html",
            "/..%2fsecret.html",
            "/task.json",
            "/missing.html",
            "/",
            "page.html\\..\\secret.html",
        ] {
            assert!(
                resolve_fixture_path(&fixture, target).is_none(),
                "{target} must refuse"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn scorecard() -> FixtureScorecard {
        FixtureScorecard {
            fixture: "sample".to_string(),
            steps_total: 4,
            steps_passed: 4,
            actions: 2,
            epoch_start: 2,
            epoch_end: 5,
            initial_frame_sha256: "a".repeat(64),
            frame_sha256: "b".repeat(64),
            png_diff_percent: 1.25,
            layout_box_accuracy_percent: 100.0,
            layout_box_max_delta_px: 0.0,
            taint_flags: vec!["region_redacted".to_string()],
            redactions: 1,
            capture_latency_p95_ms: 3.0,
            hit_test_latency_p95_ms: 1.0,
            verdict: "pass".to_string(),
            failures: Vec::new(),
        }
    }

    #[test]
    fn baseline_compare_is_bidirectional_and_ignores_latency() {
        let actual = scorecard();
        let baseline = actual.to_baseline(Vec::new());
        assert!(compare_to_baseline(&actual, &baseline).is_empty());

        // Latency drift never fails the gate.
        let mut slower = actual.clone();
        slower.capture_latency_p95_ms = 999.0;
        slower.hit_test_latency_p95_ms = 999.0;
        assert!(compare_to_baseline(&slower, &baseline).is_empty());

        // Regression: fewer steps / changed frame.
        let mut regressed = actual.clone();
        regressed.steps_passed = 3;
        regressed.frame_sha256 = "c".repeat(64);
        let problems = compare_to_baseline(&regressed, &baseline);
        assert_eq!(problems.len(), 2, "{problems:?}");

        // Unexpected improvement: baseline recorded a
        // failing step that now passes.
        let mut stale_baseline = baseline.clone();
        stale_baseline.steps_passed = 3;
        let problems = compare_to_baseline(&actual, &stale_baseline);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("promote"), "{problems:?}");
    }

    #[test]
    fn layout_box_accuracy_scores_within_tolerance_and_missing() {
        let expected = vec![
            ExpectedBox {
                role: "button".into(),
                name: "Go".into(),
                x: 10.0,
                y: 20.0,
                width: 100.0,
                height: 40.0,
            },
            ExpectedBox {
                role: "link".into(),
                name: "Next".into(),
                x: 10.0,
                y: 80.0,
                width: 60.0,
                height: 20.0,
            },
        ];
        let (accuracy, delta) = layout_box_accuracy(&expected, &expected);
        assert_eq!((accuracy, delta), (100.0, 0.0));

        let mut shifted = expected.clone();
        shifted[0].x += 1.5;
        let (accuracy, delta) = layout_box_accuracy(&shifted, &expected);
        assert_eq!((accuracy, delta), (100.0, 1.5));

        shifted[0].x += 10.0;
        let (accuracy, _) = layout_box_accuracy(&shifted, &expected);
        assert_eq!(accuracy, 50.0);

        let (accuracy, delta) = layout_box_accuracy(&expected[..1], &expected);
        assert_eq!(accuracy, 50.0);
        assert_eq!(delta, 4096.0);
    }

    #[test]
    fn p95_uses_nearest_rank() {
        assert_eq!(p95_ms(&[]), 0.0);
        assert_eq!(p95_ms(&[5.0]), 5.0);
        let samples: Vec<f64> = (1..=20).map(f64::from).collect();
        assert_eq!(p95_ms(&samples), 19.0);
        let samples: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(p95_ms(&samples), 95.0);
    }

    #[test]
    fn committed_corpus_passes_sanitization_gate() {
        let corpus_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/corpus");
        let violations = sanitize_corpus_dir(&corpus_dir);
        assert!(
            violations.is_empty(),
            "committed corpus must sanitize clean: {violations:?}"
        );
        let fixtures = discover_fixtures(&corpus_dir, None).expect("discover fixtures");
        assert!(
            (5..=8).contains(&fixtures.len()),
            "corpus must hold 5-8 fixtures, found {}",
            fixtures.len()
        );
        for (name, dir) in &fixtures {
            let task_json =
                std::fs::read_to_string(dir.join("task.json")).expect("task.json readable");
            let task = parse_task(&task_json).expect("committed task parses");
            assert_eq!(&task.name, name);
            assert!(
                task.steps.iter().any(|step| matches!(
                    step,
                    CorpusStep::Click { expect, .. }
                        | CorpusStep::TypeText { expect, .. }
                        | CorpusStep::Navigate { expect, .. }
                        | CorpusStep::ScrollContainer { expect, .. }
                        | CorpusStep::ScrollToNode { expect, .. }
                    if expect.outcome != ExpectedOutcome::Ok
                )),
                "{name} must prove at least one expected refusal"
            );
            let baseline_json =
                std::fs::read_to_string(dir.join("baseline.json")).expect("baseline readable");
            let baseline: CorpusBaseline =
                serde_json::from_str(&baseline_json).expect("baseline parses");
            assert_eq!(&baseline.fixture, name);
            assert_eq!(baseline.steps_passed, baseline.steps_total);
        }
    }
}
