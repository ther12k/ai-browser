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
//! p95 are reported on every run and gated only when the
//! operator passes an explicit p95 budget (ADR-0087):
//! release CI does, with loose anti-flake budgets derived
//! from observed CI numbers; debug/local runs do not,
//! because CI machines vary and debug capture is ~0.9s.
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

use ipc_proto::messages::{AgentAction, KeyboardKey, MouseButton, ScrollAlignment};
use ipc_proto::types::{
    DomEpoch, FrameProvenance, ObservationEnvelope, ObservedSnapshot, SemanticNode, SemanticRole,
    TabId, VisibilityState,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use crate::dispatch::ModalPrompt;
use crate::policy::{PolicyEngine, SessionPolicy};
use crate::subagent::SubagentTabHandle;
use crate::tab_client::GatedTabClient;

/// Cap on fixture directories in one corpus run. The
/// committed corpus holds 18 (ADR-0111 raised the cap
/// 17 -> 24 deliberately for the C1 workflow slices);
/// the runner allows headroom for the remaining C1
/// fixtures and single-fixture temp corpora in tests.
pub const MAX_CORPUS_FIXTURES: usize = 24;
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
/// Cap on an operator-supplied p95 budget (ADR-0087):
/// a budget above a minute gates nothing and is almost
/// certainly a units mistake, so it refuses up front
/// instead of silently never firing.
pub const MAX_P95_BUDGET_MS: f64 = 60_000.0;

/// Build profile of this benchmark binary (ADR-0083):
/// `debug` or `release`, from `cfg!(debug_assertions)`.
/// Reported on every scorecard/report so release p95
/// numbers are never mistaken for debug ones; never
/// part of the baseline (the same baseline gates both
/// profiles).
pub fn build_profile() -> &'static str {
    if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    }
}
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
    /// The action executed but its page-requested
    /// navigation did not commit (ADR-0089): fetch
    /// failure or redirect/gate refusal, document
    /// unchanged. Distinct from a dispatch refusal —
    /// the click/submit itself ran.
    NavigationFailed,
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
    /// Aligned scroll-into-view (ADR-0083): block/inline
    /// start|center|end|nearest, default nearest.
    ScrollIntoView {
        role: CorpusRole,
        name: String,
        #[serde(default)]
        block: ScrollAlignment,
        #[serde(default)]
        inline: ScrollAlignment,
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
        /// Snapshot visibility is exactly `Visible`
        /// (fully in view, unoccluded) when true.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        visible: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_equals: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focused: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checked: Option<bool>,
    },
    SelectOption {
        role: CorpusRole,
        name: String,
        option_value: String,
        #[serde(default)]
        expect: StepExpect,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm: Option<ConfirmMode>,
    },
    /// Deterministic keyboard action on the focused
    /// node (ADR-0081): tab | shift_tab | enter | escape.
    PressKey {
        key: String,
        #[serde(default)]
        expect: StepExpect,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm: Option<ConfirmMode>,
    },
    /// Policy-gated session-history traversal
    /// (ADR-0082): back | forward | reload through
    /// the gated tab client, exactly like the
    /// `navigate_history` agent tool.
    History {
        direction: String,
        #[serde(default)]
        expect: StepExpect,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm: Option<ConfirmMode>,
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
            CorpusStep::ScrollIntoView { .. } => "scroll_into_view",
            CorpusStep::ScrollContainer { .. } => "scroll_container",
            CorpusStep::Navigate { .. } => "navigate",
            CorpusStep::ExpectNode { .. } => "expect_node",
            CorpusStep::SelectOption { .. } => "select_option",
            CorpusStep::PressKey { .. } => "press_key",
            CorpusStep::History { .. } => "history",
            CorpusStep::Capture { .. } => "capture",
        }
    }

    fn is_action(&self) -> bool {
        matches!(
            self,
            CorpusStep::Click { .. }
                | CorpusStep::TypeText { .. }
                | CorpusStep::ScrollToNode { .. }
                | CorpusStep::ScrollIntoView { .. }
                | CorpusStep::ScrollContainer { .. }
                | CorpusStep::Navigate { .. }
                | CorpusStep::SelectOption { .. }
                | CorpusStep::PressKey { .. }
                | CorpusStep::History { .. }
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
        "scroll_into_view" => Some(&["kind", "role", "name", "block", "inline", "expect"]),
        "scroll_container" => Some(&["kind", "role", "name", "delta_x", "delta_y", "expect"]),
        "navigate" => Some(&["kind", "url", "expect", "confirm"]),
        "expect_node" => Some(&[
            "kind",
            "role",
            "name",
            "present",
            "actionable",
            "visible",
            "value_equals",
            "focused",
            "disabled",
            "checked",
        ]),
        "select_option" => Some(&["kind", "role", "name", "option_value", "expect", "confirm"]),
        "press_key" => Some(&["kind", "key", "expect", "confirm"]),
        "history" => Some(&["kind", "direction", "expect", "confirm"]),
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
        // ADR-0085: an approved submission can still
        // be refused by the renderer at dispatch
        // (submit-handler recheck) — the modal fired
        // and was approved, then defense-in-depth
        // refused. That pairing is exact, not a
        // loophole: verify_action_result still checks
        // the prompt count and the refusal class.
        (ExpectedOutcome::RendererRejected, Some(ConfirmMode::Approve)) => Ok(()),
        // ADR-0089: same pairing for an approved
        // cross-origin navigation whose fetch then
        // fails — modal approved, destination dead.
        (ExpectedOutcome::NavigationFailed, Some(ConfirmMode::Approve)) => Ok(()),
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
/// corpus fixture may name. Userinfo, percent-encoded
/// hosts, backslashes, whitespace/control characters, and
/// non-numeric or out-of-range ports refuse: the spelling
/// a fixture names must be the origin the runtime guard
/// will see after parsing (Dot #90 loop 1 P2-01).
pub fn is_loopback_http_url(url: &str) -> bool {
    if url.chars().any(|c| c.is_control() || c == ' ' || c == '\\') {
        return false;
    }
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.contains('@') || host.contains('%') {
        return false;
    }
    let (bare, port) = if let Some(stripped) = host.strip_prefix('[') {
        match stripped.split_once(']') {
            Some((addr, "")) => (addr, None),
            Some((addr, rest)) => match rest.strip_prefix(':') {
                Some(port) => (addr, Some(port)),
                None => return false,
            },
            None => return false,
        }
    } else {
        match host.split_once(':') {
            Some((addr, port)) => (addr, Some(port)),
            None => (host, None),
        }
    };
    if let Some(port) = port {
        match port.parse::<u32>() {
            Ok(port) if (1..=65535).contains(&port) => {}
            _ => return false,
        }
    }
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
            CorpusStep::ScrollIntoView { name, expect, .. } => {
                // block/inline are typed ScrollAlignment:
                // an unknown spelling already failed serde.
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
                visible,
                value_equals,
                focused,
                disabled,
                checked,
                ..
            } => {
                check_name(index, name)?;
                if !present
                    && (actionable.is_some()
                        || visible.is_some()
                        || value_equals.is_some()
                        || focused.is_some()
                        || disabled.is_some()
                        || checked.is_some())
                {
                    return Err(format!(
                        "step {index} expect_node present=false cannot also assert node state"
                    ));
                }
                if let Some(value) = value_equals {
                    check_text(&format!("step {index} value_equals"), value)?;
                }
            }
            CorpusStep::SelectOption {
                name,
                option_value,
                expect,
                confirm,
                ..
            } => {
                check_name(index, name)?;
                check_text(&format!("step {index} option_value"), option_value)?;
                check_expect_confirm(index, expect, *confirm)?;
            }
            CorpusStep::PressKey {
                key,
                expect,
                confirm,
            } => {
                if !matches!(
                    key.as_str(),
                    "tab" | "shift_tab" | "enter" | "escape" | "space"
                ) {
                    return Err(format!(
                        "step {index} press_key key must be tab|shift_tab|enter|escape|space"
                    ));
                }
                check_expect_confirm(index, expect, *confirm)?;
            }
            CorpusStep::History {
                direction,
                expect,
                confirm,
            } => {
                if !matches!(direction.as_str(), "back" | "forward" | "reload") {
                    return Err(format!(
                        "step {index} history direction must be back|forward|reload"
                    ));
                }
                check_expect_confirm(index, expect, *confirm)?;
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

/// Entry budget for one corpus enumeration: fixture
/// directories plus their capped files plus root files.
/// Enumeration stops when the budget is spent, so a
/// hostile tree cannot make the gate walk (or allocate)
/// without bound before the caps are checked
/// (Dot #90 loop 1 P2-03).
const MAX_CORPUS_ENTRIES: usize = MAX_CORPUS_FIXTURES * (MAX_FIXTURE_FILES + 1) + 16;

/// Recursively list corpus files (relative paths),
/// enforcing depth/file-count/size/extension/symlink
/// caps as violations rather than panics. Caps bind
/// *during* enumeration: the entry budget and the
/// per-fixture file cap stop collection as soon as they
/// are exceeded, before any file is read.
fn collect_corpus_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    files: &mut Vec<PathBuf>,
    violations: &mut Vec<SanitizerViolation>,
    budget: &mut usize,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        violations.push(violation(
            &dir.strip_prefix(root).unwrap_or(dir).display().to_string(),
            "unreadable_directory",
        ));
        return;
    };
    // Stream entries instead of collecting the whole
    // directory first: sorting a hostile directory is
    // itself unbounded work. Deterministic order is
    // restored by sorting the capped file list later.
    let mut fixture_files = 0usize;
    let mut fixture_cap_reported = false;
    for entry in entries {
        if *budget == 0 {
            violations.push(violation(".", "too_many_entries"));
            return;
        }
        *budget -= 1;
        let Ok(entry) = entry else {
            violations.push(violation(".", "unreadable_entry"));
            continue;
        };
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
            // Corpus shape is fixture/files only: a
            // directory inside a fixture is refused, not
            // descended into.
            if depth >= 1 {
                violations.push(violation(&relative, "directory_too_deep"));
                continue;
            }
            collect_corpus_files(root, &path, depth + 1, files, violations, budget);
            if *budget == 0 {
                return;
            }
        } else if file_type.is_file() {
            if depth == 1 {
                fixture_files += 1;
                if fixture_files > MAX_FIXTURE_FILES {
                    if !fixture_cap_reported {
                        violations.push(violation(&relative, "fixture_too_many_files"));
                        fixture_cap_reported = true;
                    }
                    continue;
                }
            }
            files.push(path);
        }
    }
}

/// Read at most `cap` bytes of a corpus file. The size
/// is checked from metadata first and the read itself
/// is capped with `take`, so a file that grows between
/// the check and the read still cannot allocate without
/// bound (Dot #90 loop 1 P2-03).
fn read_file_capped(path: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let metadata = std::fs::metadata(path)?;
    // Regular files only (Dot #90 loop 2 P2-03): a FIFO,
    // device, or directory reports a small (or zero)
    // metadata length, so the size check alone would let
    // `open` block on a FIFO or stream a device up to
    // the cap. Refuse before opening.
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "corpus path is not a regular file",
        ));
    }
    if metadata.len() > cap {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "corpus file exceeds its size cap",
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    let file = std::fs::File::open(path)?;
    // Re-check the opened handle: the path could have
    // been swapped between metadata and open.
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "corpus path is not a regular file",
        ));
    }
    file.take(cap + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "corpus file exceeds its size cap",
        ));
    }
    Ok(bytes)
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
    let mut budget = MAX_CORPUS_ENTRIES;
    collect_corpus_files(
        corpus_dir,
        corpus_dir,
        0,
        &mut files,
        &mut violations,
        &mut budget,
    );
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
        // ADR-0084: `.redirect` files (first line =
        // Location) are scanned like any other text
        // below, so an external hop target still
        // trips the external-url gate.
        if !matches!(extension.as_str(), "html" | "json" | "md" | "redirect") {
            violations.push(violation(&relative, "unsupported_extension"));
            continue;
        }
        let Ok(metadata) = std::fs::metadata(path) else {
            violations.push(violation(&relative, "unreadable_file"));
            continue;
        };
        if metadata.len() > MAX_CORPUS_FILE_BYTES {
            violations.push(violation(&relative, "file_too_large"));
            continue;
        }
        // Total cap binds before the read, not after the
        // whole tree has been loaded.
        total_bytes = total_bytes.saturating_add(metadata.len());
        if total_bytes > MAX_CORPUS_TOTAL_BYTES {
            violations.push(violation(".", "corpus_too_large"));
            break;
        }
        let Ok(bytes) = read_file_capped(path, MAX_CORPUS_FILE_BYTES) else {
            violations.push(violation(&relative, "unreadable_file"));
            continue;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            violations.push(violation(&relative, "invalid_utf8"));
            continue;
        };
        sanitize_text(&relative, &extension, text, &mut violations);
    }
    violations
}

/// Decode the spellings a fixture could use to hide a
/// URL from a substring scan (Dot #90 loop 1 P2-01):
/// HTML entities (`&#104;`, `&#x68;`, `&colon;`),
/// percent-encoding (bounded, repeated), and JS string
/// escapes (`\x68`, `\u0068`). The runtime network guard
/// is the real backstop; this keeps the static gate
/// honest about what it claims to refuse.
fn decode_for_scan(text: &str) -> String {
    let mut current = text.to_ascii_lowercase();
    for _ in 0..3 {
        let decoded = decode_entities(&current);
        let decoded = percent_decode_lossy(&decoded);
        let decoded = decode_js_escapes(&decoded);
        if decoded == current {
            break;
        }
        current = decoded;
    }
    current
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let Some(end) = tail.find(';').filter(|end| *end <= 12) else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..end];
        let decoded = match entity {
            "colon" => Some(':'),
            "sol" => Some('/'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "lt" => Some('<'),
            "gt" => Some('>'),
            _ => entity
                .strip_prefix("#x")
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| {
                    entity
                        .strip_prefix('#')
                        .and_then(|dec| dec.parse::<u32>().ok())
                })
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn percent_decode_lossy(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        // Byte-safe hex parse (Dot #90 loop 2 P2-02):
        // slicing `text[i + 1..i + 3]` panics when the
        // two bytes after `%` cut a multi-byte UTF-8
        // character (e.g. "100%\u{20ac}"). Parse from
        // the byte slice instead; non-ASCII bytes are
        // simply not hex digits.
        let decoded_byte = if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |byte: u8| (byte as char).to_digit(16).map(|d| d as u8);
            match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                (Some(hi), Some(lo)) => Some(hi * 16 + lo),
                _ => None,
            }
        } else {
            None
        };
        if let Some(value) = decoded_byte {
            out.push(value);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn decode_js_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let decoded = if let Some(hex) = tail.strip_prefix("\\x") {
            hex.get(..2)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                .map(|value| (value as char, 4))
        } else if let Some(hex) = tail.strip_prefix("\\u") {
            hex.get(..4)
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .and_then(char::from_u32)
                .map(|c| (c, 6))
        } else {
            None
        };
        match decoded {
            Some((c, consumed)) => {
                out.push(c.to_ascii_lowercase());
                rest = &tail[consumed..];
            }
            None => {
                out.push('\\');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// True when `text` names an http(s) URL whose host is
/// not loopback. Userinfo is stripped the way a URL
/// parser resolves it (`http://127.0.0.1@evil/` is evil).
fn names_external_url(text: &str) -> bool {
    for scheme in ["http://", "https://"] {
        let mut rest = text;
        while let Some(at) = rest.find(scheme) {
            let after = &rest[at + scheme.len()..];
            let host = after
                .split([
                    '/', '?', '#', '"', '\'', '<', '>', ' ', '\t', '\n', '\r', ')', '`',
                ])
                .next()
                .unwrap_or("");
            let host = host.rsplit('@').next().unwrap_or(host);
            let bare = if let Some(stripped) = host.strip_prefix('[') {
                stripped.split(']').next().unwrap_or("")
            } else {
                host.split(':').next().unwrap_or("")
            };
            if !matches!(bare, "127.0.0.1" | "localhost" | "::1") {
                return true;
            }
            rest = after;
        }
    }
    false
}

fn sanitize_text(
    file: &str,
    extension: &str,
    text: &str,
    violations: &mut Vec<SanitizerViolation>,
) {
    let lower = text.to_ascii_lowercase();
    // Encoded/dynamic spellings scan the decoded text,
    // plus a compact variant with string-concat glue
    // (`'htt' + 'ps://…'`) removed.
    let decoded = decode_for_scan(text);
    let compact: String = decoded
        .chars()
        .filter(|c| !matches!(c, '"' | '\'' | '`' | '+' | ' ' | '\t' | '\n' | '\r'))
        .collect();

    // External URLs: every http(s) occurrence must be
    // loopback, in plain, encoded, or concatenated
    // spelling. Other schemes that could fetch or
    // execute are refused outright.
    if names_external_url(&decoded) || names_external_url(&compact) {
        violations.push(violation(file, "external_url"));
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
        if decoded.contains(banned) || compact.contains(banned) {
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
            "<base",
            "@import",
            "url(",
            "src=",
            "src =",
            "srcset",
            "ping=",
            "formaction",
            "=\"//",
            "='//",
            // Form actions are relative fixture paths only;
            // an absolute action is a navigation the task
            // script did not declare.
            "action=\"http",
            "action='http",
            "action=http",
            "action=\"//",
            "action='//",
        ] {
            if decoded.contains(banned) {
                violations.push(violation(file, "subresource_reference"));
            }
        }
        // Dynamic network/navigation APIs: a fixture page
        // is static fictional content plus small state
        // scripts. ADR-0094 allows location.assign/href: the
        // external URL scan still applies, and the restricted-origin
        // policy pump plus renderer redirect gate enforce at runtime.
        for banned in [
            "fetch(",
            "xmlhttprequest",
            "websocket",
            "sendbeacon",
            "eval(",
            "new function",
            "location=",
            "location.replace",
            "location.reload",
            "window.open",
            "document.write",
            "import(",
            "importscripts",
        ] {
            if decoded.contains(banned) || compact.contains(banned) {
                violations.push(violation(file, "dynamic_network_api"));
            }
        }
        if decoded.contains("http-equiv") && decoded.contains("refresh") {
            violations.push(violation(file, "dynamic_network_api"));
        }
        // A prefilled password value is credential
        // material in a committed fixture, even though
        // no key=value pattern trips: refuse any
        // non-empty `value` on a password input
        // (tighten-only, ADR-0111).
        if has_prefilled_password_value(&decoded) {
            violations.push(violation(file, "prefilled_password_value"));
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

/// True when an `<input>` tag declares
/// `type="password"` and carries a non-empty `value`
/// attribute, scanning the entity/percent/JS-escape
/// decoded text so encoded spellings cannot hide it.
/// Conservative by design (Dot #188 P2): the tag end
/// is quote-aware (a `>` inside a quoted attribute
/// does not truncate the tag), EVERY `type`/`value`
/// attribute occurrence is read (duplicate attributes
/// cannot shadow the effective one), type values are
/// trimmed like the renderer, and an unterminated
/// tag/quote that mentions both is refused rather
/// than guessed at. Attribute order and quote style
/// do not matter; an empty or absent value is the
/// only accepted shape for a credential field in a
/// committed fixture.
fn has_prefilled_password_value(decoded: &str) -> bool {
    let mut rest = decoded;
    while let Some(at) = rest.find("<input") {
        let after_name = &rest[at + "<input".len()..];
        // `<inputx` is a different element; a real input
        // tag name ends at whitespace, `/`, or `>`.
        if !after_name
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c == '/' || c == '>')
        {
            rest = after_name;
            continue;
        }
        let (tag, terminated) = scan_tag(after_name);
        let types = attr_values(tag, "type");
        let values = attr_values(tag, "value");
        let is_password = types.iter().any(|t| t.trim() == "password");
        // Duplicate `type` attributes disagreeing with
        // each other are ambiguous markup: with a
        // non-empty value present, refuse conservatively
        // instead of trusting first-wins parsing.
        let ambiguous_type = types.len() > 1 && types.iter().any(|t| t.trim() != types[0].trim());
        if (is_password || ambiguous_type) && values.iter().any(|v| !v.is_empty()) {
            return true;
        }
        if !terminated
            && tag.contains("password")
            && values.iter().any(|v| !v.is_empty())
        {
            return true;
        }
        rest = after_name;
    }
    false
}

/// Return the tag body up to the first unquoted `>`
/// and whether that terminator was found. Quoted
/// attribute values may contain `>` without ending
/// the tag, matching HTML tokenization.
fn scan_tag(after_name: &str) -> (&str, bool) {
    let mut quote: Option<char> = None;
    for (i, c) in after_name.char_indices() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => quote = Some(c),
                '>' => return (&after_name[..i], true),
                _ => {}
            },
        }
    }
    (after_name, false)
}

/// Read every occurrence of one attribute value from
/// a single lowercased tag body: `name="v"`,
/// `name='v'`, or `name=v`. The name must start at
/// an attribute boundary so `data-type` never reads
/// as `type`.
fn attr_values(tag: &str, name: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut rest = tag;
    while let Some(at) = rest.find(name) {
        let before_ok = at == 0
            || (!rest.as_bytes()[at - 1].is_ascii_alphanumeric()
                && rest.as_bytes()[at - 1] != b'-'
                && rest.as_bytes()[at - 1] != b'_');
        let after = rest[at + name.len()..].trim_start();
        if before_ok {
            if let Some(after) = after.strip_prefix('=') {
                let after = after.trim_start();
                if let Some(quoted) = after.strip_prefix(['"', '\'']) {
                    let quote = after.as_bytes()[0] as char;
                    values.push(quoted.chars().take_while(|c| *c != quote).collect());
                } else {
                    values.push(
                        after
                            .chars()
                            .take_while(|c| !c.is_whitespace() && *c != '>' && *c != '/')
                            .collect(),
                    );
                }
            }
        }
        rest = &rest[at + name.len()..];
    }
    values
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
    // ADR-0084: `.redirect` files answer 302 (see
    // serve_fixture_dir); everything else stays html.
    if candidate
        .extension()
        .is_none_or(|ext| ext != "html" && ext != "redirect")
    {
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
/// port. GET serves `.html` files inside the directory;
/// POST to an `.html` path answers an echo page naming
/// the exact request body and content type received
/// (ADR-0085, so a fixture proves what was sent), and
/// POST to a `*.redirect` path answers 303. Everything
/// is size-capped and request-count-capped; every
/// refusal is a bare status line with no path echo.
/// This is deliberately not a general file server.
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
                // Read headers plus the declared body
                // (ADR-0085 POST echo), bounded: a
                // fixture request is small by
                // construction, anything larger is
                // truncated and simply will not match
                // the fixture's expectations.
                let mut raw: Vec<u8> = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    let read = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut buf))
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                        .unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..read]);
                    let text = String::from_utf8_lossy(&raw);
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let content_length = text[..head_end]
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0)
                            .min(64 * 1024);
                        if raw.len() >= head_end + 4 + content_length {
                            break;
                        }
                    }
                    if raw.len() > 128 * 1024 {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&raw).into_owned();
                let (head, request_body) = match request.split_once("\r\n\r\n") {
                    Some((head, body)) => (head.to_string(), body.to_string()),
                    None => (request.clone(), String::new()),
                };
                let mut parts = head.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let target = parts.next().unwrap_or("").to_string();
                let content_type = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.trim()
                            .eq_ignore_ascii_case("content-type")
                            .then(|| value.trim().to_string())
                    })
                    .unwrap_or_default();
                let method = method.as_str();
                let target = target.as_str();
                // ADR-0084: a `*.redirect` fixture file
                // whose first line is a Location target
                // answers 302, so corpus fixtures can
                // prove redirect-hop re-gating end to end.
                let redirect_to = if method == "GET" || method == "POST" {
                    resolve_fixture_path(&dir, target).and_then(|path| {
                        if path.extension().is_some_and(|e| e == "redirect") {
                            read_file_capped(&path, MAX_CORPUS_FILE_BYTES)
                                .ok()
                                .and_then(|bytes| String::from_utf8(bytes).ok())
                                .and_then(|text| {
                                    text.lines().next().map(str::trim).map(str::to_string)
                                })
                                .filter(|loc| !loc.is_empty() && !loc.contains(['\r', '\n']))
                        } else {
                            None
                        }
                    })
                } else {
                    None
                };
                let (status, body): (&str, Vec<u8>) = if method == "POST" && redirect_to.is_some() {
                    // ADR-0085: POST to a redirect
                    // fixture answers 303 See Other, so
                    // the follow-up must be a bodyless
                    // GET.
                    ("303 See Other", Vec::new())
                } else if method == "POST" {
                    // ADR-0085 echo: only to an existing
                    // .html fixture path, and the body
                    // is HTML-escaped before it lands
                    // in the page — the echo proves the
                    // exact bytes received without
                    // letting them become markup.
                    match resolve_fixture_path(&dir, target) {
                        Some(path) if path.extension().is_some_and(|e| e == "html") => {
                            let escape = |text: &str| {
                                text.replace('&', "&amp;")
                                    .replace('<', "&lt;")
                                    .replace('>', "&gt;")
                            };
                            let escaped = escape(&request_body);
                            let content_type = escape(&content_type);
                            let page = format!(
                                "<!DOCTYPE html><html><head><title>Fictional POST echo</title></head>\
                                 <body><h1>Fictional POST received</h1>\
                                 <p>Fictional content type: {content_type}</p>\
                                 <p>Fictional body: {escaped}</p></body></html>"
                            );
                            ("200 OK", page.into_bytes())
                        }
                        _ => ("404 Not Found", Vec::new()),
                    }
                } else if method != "GET" {
                    ("405 Method Not Allowed", Vec::new())
                } else if redirect_to.is_some() {
                    ("302 Found", Vec::new())
                } else {
                    match resolve_fixture_path(&dir, target) {
                        Some(path) => match read_file_capped(&path, MAX_CORPUS_FILE_BYTES) {
                            Ok(bytes) => ("200 OK", bytes),
                            Err(_) => ("404 Not Found", Vec::new()),
                        },
                        None => ("404 Not Found", Vec::new()),
                    }
                };
                let location = redirect_to
                    .as_ref()
                    .map(|loc| format!("location: {loc}\r\n"))
                    .unwrap_or_default();
                let header = format!(
                    "HTTP/1.1 {status}\r\n{location}content-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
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
/// deliberately absent: budgets gate the run (ADR-0087),
/// never the committed baseline.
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
    /// Percent of pixels that changed between the
    /// fixture's initial frame and its final frame —
    /// i.e. how much the task itself visibly changed
    /// the page. This is NOT a diff against the
    /// baseline or Chromium: a large value (e.g.
    /// search-results 17.6563%) is expected when the
    /// task replaces most of the page, and it is gated
    /// by exact comparison to this recorded baseline
    /// value, so score 100 with 17.6563% is consistent.
    /// The old ambiguous name is accepted on read.
    #[serde(alias = "png_diff_percent")]
    pub initial_to_final_png_change_percent: f64,
    pub layout_box_accuracy_percent: f64,
    pub layout_box_max_delta_px: f64,
    pub taint_flags: Vec<String>,
    pub redactions: usize,
    /// Final-frame visual verification (ADR-0083) held
    /// when this baseline was promoted. Baselines
    /// promoted before the field existed read as `true`
    /// (they were recorded through the same verified
    /// capture path), so existing baselines need no
    /// rewrite; a hand-edited `false` mismatches every
    /// verified run and fails the comparison.
    #[serde(default = "default_true")]
    pub final_frame_verified: bool,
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
    /// Initial-to-final frame pixel-change percent
    /// (task-visible change, not a baseline/Chromium
    /// diff); see [`CorpusBaseline`].
    pub initial_to_final_png_change_percent: f64,
    pub layout_box_accuracy_percent: f64,
    pub layout_box_max_delta_px: f64,
    pub taint_flags: Vec<String>,
    pub redactions: usize,
    pub capture_latency_p95_ms: f64,
    pub hit_test_latency_p95_ms: f64,
    /// `debug`/`release` profile of the benchmark binary
    /// (ADR-0083); informational, never baseline-gated.
    pub build_profile: String,
    /// Latency samples actually taken for this fixture
    /// (capture + hit-test pairs); the p95 fields are
    /// meaningless without it.
    pub latency_sample_count: usize,
    /// Final-frame visual verification (ADR-0083):
    /// provenance present, provenance/frame epochs equal
    /// the final snapshot epoch pair, provenance viewport
    /// equals the task viewport, and every deterministic
    /// sampled recapture reproduced the final frame hash.
    /// Gated in `compare_to_baseline` together with the
    /// baseline frame sha256 equality.
    pub final_frame_verified: bool,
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
            initial_to_final_png_change_percent: 0.0,
            layout_box_accuracy_percent: 0.0,
            layout_box_max_delta_px: 0.0,
            taint_flags: Vec::new(),
            redactions: 0,
            capture_latency_p95_ms: 0.0,
            hit_test_latency_p95_ms: 0.0,
            build_profile: build_profile().to_string(),
            latency_sample_count: 0,
            final_frame_verified: false,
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
            initial_to_final_png_change_percent: self.initial_to_final_png_change_percent,
            layout_box_accuracy_percent: self.layout_box_accuracy_percent,
            layout_box_max_delta_px: self.layout_box_max_delta_px,
            taint_flags: self.taint_flags.clone(),
            redactions: self.redactions,
            final_frame_verified: self.final_frame_verified,
            expected_boxes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BenchmarkSummary {
    /// `debug`/`release` profile of the benchmark binary
    /// (ADR-0083), so a release p95 run is labeled as
    /// such in CI logs.
    pub build_profile: String,
    /// Configured latency samples per fixture; each
    /// scorecard reports the count actually taken.
    pub latency_sample_count: usize,
    /// p95 budgets this run gated on, when the operator
    /// set them (ADR-0087); `null` means reported only.
    /// Carried in the summary so a CI log shows which
    /// budget a green run actually satisfied.
    pub capture_p95_budget_ms: Option<f64>,
    pub hit_test_p95_budget_ms: Option<f64>,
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

/// Per-fixture p95 budget failures (ADR-0087). Only a
/// budget the operator explicitly set gates; an unset
/// budget reports without failing, and the baseline
/// comparison never sees latency either way, so budgets
/// cannot be promoted into `baseline.json`. A fixture
/// that took no latency samples (p95 0.0) already fails
/// on its sampling failure; it does not also claim a
/// budget breach.
pub fn latency_budget_failures(
    fixture: &str,
    capture_p95_ms: f64,
    hit_test_p95_ms: f64,
    capture_budget_ms: Option<f64>,
    hit_test_budget_ms: Option<f64>,
) -> Vec<String> {
    let mut failures = Vec::new();
    if let Some(budget) = capture_budget_ms {
        if capture_p95_ms > budget {
            failures.push(format!(
                "{fixture}: capture p95 {capture_p95_ms:.2}ms exceeds the {budget:.2}ms budget (ADR-0087)"
            ));
        }
    }
    if let Some(budget) = hit_test_budget_ms {
        if hit_test_p95_ms > budget {
            failures.push(format!(
                "{fixture}: hit-test p95 {hit_test_p95_ms:.2}ms exceeds the {budget:.2}ms budget (ADR-0087)"
            ));
        }
    }
    failures
}

/// Layout-box accuracy of actual boxes against expected:
/// percent of boxes (expected plus any extra actual)
/// whose role+name match is present with every side
/// within [`LAYOUT_BOX_TOLERANCE_PX`], plus the worst
/// per-side delta. Missing, extra, and duplicate boxes
/// all lower the accuracy and report the 4096px sentinel
/// delta (JSON has no infinity; the sentinel is far
/// beyond any tolerance). An empty expected set is not
/// vacuously perfect: it scores 0 with the sentinel, so
/// a baseline that lost its boxes can never pass
/// (Dot #90 loop 1 P2-02).
pub fn layout_box_accuracy(actual: &[ExpectedBox], expected: &[ExpectedBox]) -> (f64, f64) {
    if expected.is_empty() {
        return (0.0, 4096.0);
    }
    let mut actual_by_key: BTreeMap<(&str, &str), &ExpectedBox> = BTreeMap::new();
    let mut extra = 0usize;
    for b in actual {
        // A duplicate role+name is an extra box, not a
        // silent overwrite of the first.
        if actual_by_key
            .insert((b.role.as_str(), b.name.as_str()), b)
            .is_some()
        {
            extra += 1;
        }
    }
    let expected_keys: std::collections::BTreeSet<(&str, &str)> = expected
        .iter()
        .map(|b| (b.role.as_str(), b.name.as_str()))
        .collect();
    extra += actual_by_key
        .keys()
        .filter(|key| !expected_keys.contains(key))
        .count();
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
    if extra > 0 {
        worst = worst.max(4096.0);
    }
    let denominator = expected.len() + extra;
    (
        round4(accurate as f64 * 100.0 / denominator as f64),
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
    // Final-frame visual verification (ADR-0083) is
    // gated, not just reported: an unverified final frame
    // (missing provenance, epoch/viewport mismatch, or a
    // nondeterministic sampled recapture) fails even when
    // its sha256 happens to match, and a baseline recorded
    // unverified mismatches a verified run. No weakening:
    // promotion requires `final_frame_verified` too.
    if !actual.final_frame_verified {
        problems.push(format!(
            "{fixture}: final frame was not visually verified (provenance/epoch/viewport/recapture check failed)"
        ));
    }
    if actual.final_frame_verified != baseline.final_frame_verified {
        problems.push(format!(
            "{fixture}: final_frame_verified {} != baseline {}; promote the baseline explicitly after review",
            actual.final_frame_verified, baseline.final_frame_verified
        ));
    }
    // The initial-to-final change percent is a ratio:
    // anything non-finite or outside 0..=100 (including
    // the -1.0 "could not compute" sentinel) fails
    // outright, on either side, before the exact-value
    // comparison below.
    for (label, value) in [
        ("actual", actual.initial_to_final_png_change_percent),
        ("baseline", baseline.initial_to_final_png_change_percent),
    ] {
        if !value.is_finite() || !(0.0..=100.0).contains(&value) {
            problems.push(format!(
                "{fixture}: {label} initial_to_final_png_change_percent {value} is outside 0..=100"
            ));
        }
    }
    if (actual.initial_to_final_png_change_percent - baseline.initial_to_final_png_change_percent)
        .abs()
        > 0.01
    {
        problems.push(format!(
            "{fixture}: initial_to_final_png_change_percent {} != baseline {} (initial-to-final task-visible change, gated by exact baseline value)",
            actual.initial_to_final_png_change_percent, baseline.initial_to_final_png_change_percent
        ));
    }
    if baseline.expected_boxes.is_empty() {
        problems.push(format!(
            "{fixture}: baseline expected_boxes is empty; an empty baseline cannot pass"
        ));
    }
    if baseline.expected_boxes.len() > MAX_BASELINE_BOXES {
        problems.push(format!(
            "{fixture}: baseline expected_boxes holds {} boxes, cap is {MAX_BASELINE_BOXES}",
            baseline.expected_boxes.len()
        ));
    }
    // The worst-delta field is gated, not just reported:
    // beyond tolerance fails outright, and any drift from
    // the recorded delta (geometry moved inside the
    // tolerance) needs an explicit reviewed promotion.
    if actual.layout_box_max_delta_px > LAYOUT_BOX_TOLERANCE_PX {
        problems.push(format!(
            "{fixture}: layout_box_max_delta_px {} exceeds the {LAYOUT_BOX_TOLERANCE_PX}px tolerance",
            actual.layout_box_max_delta_px
        ));
    } else if (actual.layout_box_max_delta_px - baseline.layout_box_max_delta_px).abs() > 0.01 {
        problems.push(format!(
            "{fixture}: layout_box_max_delta_px {} != baseline {}; promote the baseline explicitly after review",
            actual.layout_box_max_delta_px, baseline.layout_box_max_delta_px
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
    /// Optional per-fixture capture p95 budget in
    /// milliseconds (ADR-0087). `None` (the default)
    /// reports latency without gating it; `Some(budget)`
    /// fails any fixture whose capture p95 exceeds it.
    /// Release CI passes a loose budget; debug/local runs
    /// leave it unset.
    pub capture_p95_budget_ms: Option<f64>,
    /// Optional per-fixture hit-test (snapshot
    /// actionability extraction) p95 budget in
    /// milliseconds; same contract as
    /// `capture_p95_budget_ms`.
    pub hit_test_p95_budget_ms: Option<f64>,
}

impl BenchmarkOptions {
    pub fn new(renderer_exe: PathBuf) -> Self {
        Self {
            renderer_exe,
            promote_baseline: false,
            only_fixture: None,
            latency_samples: DEFAULT_LATENCY_SAMPLES,
            fixture_timeout: Duration::from_secs(30),
            capture_p95_budget_ms: None,
            hit_test_p95_budget_ms: None,
        }
    }
}

/// Discover fixture directories (sorted, name-validated).
/// Enumeration is budgeted and the fixture cap binds as
/// soon as it is exceeded — before the whole directory
/// has been walked (Dot #90 loop 1 P2-03). Symlinked
/// fixture directories refuse: the sanitizer already
/// rejects symlinks, and discovery must not follow one
/// the gate could not see into.
fn discover_fixtures(
    corpus_dir: &Path,
    only: Option<&str>,
) -> Result<Vec<(String, PathBuf)>, String> {
    let entries = std::fs::read_dir(corpus_dir)
        .map_err(|err| format!("cannot read corpus dir {}: {err}", corpus_dir.display()))?;
    let mut fixtures = Vec::new();
    let mut budget = MAX_CORPUS_ENTRIES;
    for entry in entries {
        if budget == 0 {
            return Err("corpus directory holds too many entries".to_string());
        }
        budget -= 1;
        let entry = entry.map_err(|err| format!("cannot read corpus entry: {err}"))?;
        let file_type = entry
            .file_type()
            .map_err(|err| format!("cannot stat corpus entry: {err}"))?;
        if file_type.is_symlink() {
            return Err("corpus fixture directory must not be a symlink".to_string());
        }
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(format!(
                "corpus fixture directory {name:?} must be [a-z0-9-]"
            ));
        }
        if only.is_none_or(|only| only == name) {
            fixtures.push((name, entry.path()));
            if fixtures.len() > MAX_CORPUS_FIXTURES {
                return Err(format!(
                    "corpus holds more than {MAX_CORPUS_FIXTURES} fixtures, cap is {MAX_CORPUS_FIXTURES}"
                ));
            }
        }
    }
    fixtures.sort();
    if fixtures.is_empty() {
        return Err(match only {
            Some(name) => format!("corpus fixture {name:?} not found"),
            None => "corpus contains no fixture directories".to_string(),
        });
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
    if options.latency_samples == 0 || options.latency_samples > MAX_LATENCY_SAMPLES {
        return Err(format!(
            "latency_samples {} must be within 1..={MAX_LATENCY_SAMPLES}",
            options.latency_samples
        ));
    }
    if options.fixture_timeout.is_zero() {
        return Err("fixture_timeout must not be zero".to_string());
    }
    for (name, budget) in [
        ("capture_p95_budget_ms", options.capture_p95_budget_ms),
        ("hit_test_p95_budget_ms", options.hit_test_p95_budget_ms),
    ] {
        if let Some(budget) = budget {
            if !budget.is_finite() || budget <= 0.0 || budget > MAX_P95_BUDGET_MS {
                return Err(format!(
                    "{name} {budget} must be finite and within (0, {MAX_P95_BUDGET_MS}]"
                ));
            }
        }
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
        build_profile: build_profile().to_string(),
        latency_sample_count: options.latency_samples,
        capture_p95_budget_ms: options.capture_p95_budget_ms,
        hit_test_p95_budget_ms: options.hit_test_p95_budget_ms,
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
    let task_json = match read_file_capped(&task_path, MAX_CORPUS_FILE_BYTES).and_then(|bytes| {
        String::from_utf8(bytes)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
    }) {
        Ok(json) => json,
        Err(_) => {
            return FixtureScorecard::failed(name, 0, format!("{name}: cannot read task.json"))
        }
    };
    let task = match parse_task(&task_json) {
        Ok(task) => task,
        Err(_) => {
            return FixtureScorecard::failed(name, 0, format!("{name}: task.json is invalid"))
        }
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
    /// One-shot declared decision for the next prompt
    /// only (Dot #90 loop 2 P3): consumed by the first
    /// prompt that fires, so a step declaring
    /// `confirm: approve` cannot approve a second,
    /// undeclared modal in the same step. Later prompts
    /// fall back to the default reject.
    next_decision: Option<bool>,
    prompts: usize,
}

/// Answer one confirmation prompt, consuming the
/// declared one-shot decision.
fn answer_prompt(state: &mut ConfirmState) -> bool {
    state.prompts += 1;
    state.next_decision.take().unwrap_or(false)
}

/// Operator diagnostics. Callers pass static labels
/// (plus fixture/step/outcome words) only — never a raw
/// error or page-derived string (Dot #90 loop 2 P3).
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
/// `contains` check and classification; it never enters
/// the scorecard or diagnostics (Dot #90 loop 2 P3:
/// raw errors can carry page-derived text).
fn classify_error(message: &str) -> Option<ExpectedOutcome> {
    if message.starts_with("blocked by policy:") {
        Some(ExpectedOutcome::PolicyDenied)
    } else if message == "user rejected action in confirmation modal" {
        Some(ExpectedOutcome::ConfirmationRejected)
    } else if message.starts_with("renderer rejected action:") {
        Some(ExpectedOutcome::RendererRejected)
    } else if message.starts_with("navigation failed:") {
        Some(ExpectedOutcome::NavigationFailed)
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
        ExpectedOutcome::NavigationFailed => "navigation_failed",
        ExpectedOutcome::NodeAbsent => "node_absent",
    }
}

/// Verify one action result against its expectation,
/// including that a confirmation modal fired exactly
/// when the step declared one.
fn verify_action_result(
    result: &Result<ObservationEnvelope, String>,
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
            debug_log(&format!(
                "action error classified as {}",
                classify_error(message)
                    .map(outcome_name)
                    .unwrap_or("unclassified_error")
            ));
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

/// RAII cleanup for a fixture's shared-memory directory.
/// The per-fixture timeout drops the run future wherever
/// it is suspended; cleanup that only runs on the normal
/// path would leak the directory (and its frame files)
/// on every timeout (Dot #90 loop 1 P2-03). Declared
/// before the renderer child so the child (kill-on-drop)
/// is dropped first.
struct ShmDirGuard(PathBuf);

impl Drop for ShmDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// RAII abort for the confirmation responder task, for
/// the same timeout-drop reason.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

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
    let _shm_guard = ShmDirGuard(shm_dir.clone());
    let mut command = tokio::process::Command::new(&options.renderer_exe);
    // Scrubbed env + required OS sandbox (ADR-0096); the allowed
    // origin is the runtime offline guard (P2-01): the renderer's
    // network client may only fetch this fixture origin, whatever
    // URL the page constructs.
    crate::sandbox::configure_renderer_command(
        &mut command,
        &ipc_addr.to_string(),
        1,
        &shm_dir,
        Some(&server.origin),
        None,
    );
    let mut child = match command.kill_on_drop(true).spawn() {
        Ok(child) => child,
        Err(err) => {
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
            return FixtureScorecard::failed(
                name,
                steps_total,
                format!("{name}: tab_renderer did not connect"),
            );
        }
    };

    let (modal_tx, mut modal_rx) = mpsc::channel::<ModalPrompt>(8);
    let confirm_state = Arc::new(StdMutex::new(ConfirmState {
        next_decision: None,
        prompts: 0,
    }));
    let responder_state = Arc::clone(&confirm_state);
    let responder = AbortOnDrop(tokio::spawn(async move {
        while let Some(prompt) = modal_rx.recv().await {
            let approve = {
                let mut state = responder_state.lock().expect("confirm state lock");
                answer_prompt(&mut state)
            };
            let _ = prompt.responder.send(approve);
        }
    }));
    // Corpus modal responses keep the default non-human Harness attribution.
    let client = GatedTabClient::new(stream, TabId(1), modal_tx, None)
        .with_shm_dir(shm_dir.clone())
        .with_rpc_timeout(Duration::from_secs(5));

    // The corpus session is restricted to the fixture
    // origin at the policy layer too (P2-01): navigate /
    // link-click off-origin hard-denies, no confirmation
    // can approve it. The action budget is sized to the
    // bounded task (steps + captures + latency samples +
    // slack) — policy still enforces it, and every
    // hard-deny rule stays in force.
    let mut session = SessionPolicy::default();
    session.task_origin = Some(server.origin.clone());
    session.allowed_origins.insert(server.origin.clone());
    session.restricted_origin = Some(server.origin.clone());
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
    // Responder abort + shm removal run through the RAII
    // guards, including on the timeout-drop path.
    drop(responder);
    scorecard
}

/// The benchmark viewport binds every observation
/// (Dot #90 loop 1 P2-04): snapshot geometry, layout
/// boxes, and capture provenance must all name the task
/// viewport, not the renderer's default. A mismatch is
/// a fixture failure, never a silent re-interpretation
/// of boxes measured at another size.
fn verify_snapshot_viewport(snapshot: &ObservedSnapshot, task: &CorpusTask) -> Result<(), String> {
    let viewport = snapshot.viewport;
    if viewport.x != 0.0
        || viewport.y != 0.0
        || viewport.width != task.viewport.width as f32
        || viewport.height != task.viewport.height as f32
    {
        return Err(format!(
            "snapshot viewport {}x{} does not match task viewport {}x{}",
            viewport.width, viewport.height, task.viewport.width, task.viewport.height
        ));
    }
    Ok(())
}

fn verify_frame_viewport(
    frame: &crate::visual_verify::VerifiedFrame,
    task: &CorpusTask,
) -> Result<(), String> {
    let provenance = frame
        .provenance()
        .ok_or_else(|| "frame carries no provenance".to_string())?;
    if provenance.viewport_width != task.viewport.width
        || provenance.viewport_height != task.viewport.height
    {
        return Err(format!(
            "frame provenance viewport {}x{} does not match task viewport {}x{}",
            provenance.viewport_width,
            provenance.viewport_height,
            task.viewport.width,
            task.viewport.height
        ));
    }
    Ok(())
}

/// Final-frame visual verification (ADR-0083): the
/// final frame must carry provenance, its frame +
/// provenance epoch pair must equal the final snapshot's
/// epoch pair, its provenance viewport must equal the
/// task viewport, and the deterministic sampled
/// recaptures must have reproduced its hash. Baseline
/// sha256 equality is gated separately in
/// `compare_to_baseline`; both must hold.
fn verify_final_frame(
    provenance: Option<&FrameProvenance>,
    frame_epoch: DomEpoch,
    final_snapshot: &ObservedSnapshot,
    task: &CorpusTask,
    recapture_hash_equal: bool,
) -> bool {
    let Some(provenance) = provenance else {
        return false;
    };
    recapture_hash_equal
        && frame_epoch == final_snapshot.epoch
        && provenance.dom_epoch == final_snapshot.epoch
        && provenance.layout_paint_epoch == final_snapshot.layout_epoch
        && provenance.viewport_width == task.viewport.width
        && provenance.viewport_height == task.viewport.height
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

    // Bind the task viewport in the renderer before any
    // observation (P2-04): layout, snapshot geometry,
    // actionability, and captures then all measure the
    // same size the baseline was recorded at.
    if client
        .resize_viewport(task.viewport.width, task.viewport.height)
        .await
        .is_err()
    {
        debug_log("viewport bind failed");
        return FixtureScorecard::failed(
            name,
            steps_total,
            format!("{name}: viewport bind failed"),
        );
    }

    // Observe-verify: navigate to the start page through
    // gated dispatch, then take the initial verified
    // frame whose provenance must match the snapshot.
    let start_url = format!("{origin}/{}", task.start);
    let initial_snapshot = match client.navigate(policy, &start_url).await {
        Ok(snapshot) => snapshot,
        Err(_) => {
            debug_log("start navigate failed");
            return FixtureScorecard::failed(
                name,
                steps_total,
                format!("{name}: start navigation failed"),
            );
        }
    };
    if let Err(reason) = verify_snapshot_viewport(&initial_snapshot, task) {
        return FixtureScorecard::failed(name, steps_total, format!("{name}: {reason}"));
    }
    // Page request queued by an inline
    // script during the start navigation (ADR-0091)
    // pumps through policy before the initial frame,
    // like any other owner drain point.
    let initial_snapshot = match client.pump_page_history_traversals(policy).await {
        Ok(Some(pumped)) => pumped,
        Ok(None) => initial_snapshot,
        Err(_) => {
            debug_log("initial page request pump failed");
            return FixtureScorecard::failed(
                name,
                steps_total,
                format!("{name}: initial page request pump failed"),
            );
        }
    };
    if let Err(reason) = verify_snapshot_viewport(&initial_snapshot, task) {
        return FixtureScorecard::failed(name, steps_total, format!("{name}: {reason}"));
    }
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
        Err(_) => {
            debug_log("initial capture failed");
            return FixtureScorecard::failed(
                name,
                steps_total,
                format!("{name}: initial verified capture failed"),
            );
        }
    };
    if let Err(reason) = verify_frame_viewport(&initial_frame, task) {
        return FixtureScorecard::failed(name, steps_total, format!("{name}: {reason}"));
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
        // Drain page requests the step
        // queued (ADR-0091: JS back/forward) after the
        // action and before the next observe, through
        // the same policy gate. A pump transport failure
        // fails the step; a dropped request (cross-
        // document, confirmation-required, stale, chain
        // cap) is the designed silent outcome.
        let outcome = match outcome {
            Ok(()) => match client.pump_page_history_traversals(policy).await {
                Ok(_) => Ok(()),
                Err(_) => Err("page request pump failed".to_string()),
            },
            Err(reason) => Err(reason),
        };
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
        Err(_) => {
            debug_log("final snapshot failed");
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
                0,
                false,
                failures,
            );
        }
    };
    if let Err(reason) = verify_snapshot_viewport(&final_snapshot, task) {
        failures.push(format!("{name}: {reason}"));
    }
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
        Err(_) => {
            debug_log("final capture failed");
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
                0,
                false,
                failures,
            );
        }
    };
    if let Err(reason) = verify_frame_viewport(&final_frame, task) {
        failures.push(format!("{name}: {reason}"));
    }
    // Box truncation is explicit failure (P2-02): a
    // snapshot with more named boxes than the baseline
    // cap must not silently compare a prefix.
    let actual_boxes = match snapshot_boxes(&final_snapshot) {
        Ok(boxes) => boxes,
        Err(reason) => {
            failures.push(format!("{name}: {reason}"));
            Vec::new()
        }
    };

    // Latency samples at the final state: snapshot
    // extraction recomputes actionability hit-tests in
    // the renderer, capture re-rasterizes through policy.
    // Every sampled capture must reproduce the final
    // frame hash exactly (determinism), and epochs must
    // not move.
    let failures_before_sampling = failures.len();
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
        if let Err(reason) = verify_snapshot_viewport(&sampled_snapshot, task) {
            failures.push(format!("{name}: {reason}"));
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
            Err(_) => {
                debug_log("latency capture failed");
                failures.push(format!("{name}: latency capture sample failed"));
                break;
            }
        }
    }

    // Final-frame visual verification (ADR-0083): every
    // sampled recapture completed with the final hash
    // and no sampling failure, on top of provenance /
    // epoch-pair / viewport agreement with the final
    // snapshot. A failure here is a fixture failure in
    // its own right, before the baseline comparison.
    let recapture_hash_equal = capture_samples.len() == options.latency_samples
        && failures.len() == failures_before_sampling;
    let final_frame_verified = verify_final_frame(
        final_frame.provenance(),
        final_frame.epoch(),
        &final_snapshot,
        task,
        recapture_hash_equal,
    );
    if !final_frame_verified {
        failures.push(format!(
            "{name}: final frame visual verification failed (provenance/epoch/viewport/recapture)"
        ));
    }
    let latency_sample_count = capture_samples.len();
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
        latency_sample_count,
        final_frame_verified,
        failures,
    );

    // p95 budget gate (ADR-0087), before baseline
    // compare/promote: a breached budget is a fixture
    // failure, so it also blocks baseline promotion.
    scorecard.failures.extend(latency_budget_failures(
        name,
        scorecard.capture_latency_p95_ms,
        scorecard.hit_test_latency_p95_ms,
        options.capture_p95_budget_ms,
        options.hit_test_p95_budget_ms,
    ));

    // Baseline: compare, or promote only on the explicit
    // operator flag and only for a fully passing fixture.
    let baseline_path = fixture_dir.join("baseline.json");
    if options.promote_baseline {
        // A baseline is keyed by role+name, so duplicate
        // boxes cannot be promoted honestly: accuracy
        // against such a baseline could never reproduce
        // the promoted 100%. Refuse, like a failing
        // fixture (Dot #90 loop 2 P2-01).
        let has_duplicate_boxes = {
            let mut seen = std::collections::BTreeSet::new();
            actual_boxes
                .iter()
                .any(|b| !seen.insert((b.role.as_str(), b.name.as_str())))
        };
        if scorecard.failures.is_empty()
            && scorecard.final_frame_verified
            && steps_passed == steps_total
            && !actual_boxes.is_empty()
            && !has_duplicate_boxes
        {
            // Accuracy against its own boxes is 100% by
            // construction; the committed boxes are what
            // future runs are measured against. An empty
            // box set never promotes (P2-02).
            scorecard.layout_box_accuracy_percent = 100.0;
            scorecard.layout_box_max_delta_px = 0.0;
            let baseline = scorecard.to_baseline(actual_boxes);
            match serde_json::to_string_pretty(&baseline) {
                Ok(json) => {
                    // Atomic promote: write beside the
                    // baseline and rename, so an interrupted
                    // promote cannot leave a torn baseline.
                    let temp_path = fixture_dir.join("baseline.json.tmp");
                    let written = std::fs::write(&temp_path, format!("{json}\n"))
                        .and_then(|()| std::fs::rename(&temp_path, &baseline_path));
                    if written.is_err() {
                        let _ = std::fs::remove_file(&temp_path);
                        scorecard
                            .failures
                            .push(format!("{name}: cannot write baseline.json"));
                    }
                }
                Err(_) => scorecard
                    .failures
                    .push(format!("{name}: cannot serialize baseline")),
            }
        } else {
            scorecard.failures.push(format!(
                "{name}: refusing to promote a baseline for a failing fixture"
            ));
        }
    } else {
        let baseline_json =
            read_file_capped(&baseline_path, MAX_CORPUS_FILE_BYTES).and_then(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
            });
        match baseline_json {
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
                Err(_) => scorecard
                    .failures
                    .push(format!("{name}: baseline.json is invalid")),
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
    latency_sample_count: usize,
    final_frame_verified: bool,
    mut failures: Vec<String>,
) -> FixtureScorecard {
    let (frame_sha256, initial_to_final_png_change_percent, taint_flags, redactions) =
        match final_frame {
            Some(frame) => {
                let diff = match compositor::visual_diff::visual_diff_png(
                    initial_frame.png(),
                    frame.png(),
                ) {
                    Ok(report) => round4(report.differing_ratio * 100.0),
                    Err(_) => {
                        failures.push(format!(
                            "{name}: initial-to-final PNG change could not be computed"
                        ));
                        -1.0
                    }
                };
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
        initial_to_final_png_change_percent,
        // Filled by the baseline comparison (or promotion)
        // in `execute_fixture`.
        layout_box_accuracy_percent: 0.0,
        layout_box_max_delta_px: 0.0,
        taint_flags,
        redactions,
        capture_latency_p95_ms,
        hit_test_latency_p95_ms,
        build_profile: build_profile().to_string(),
        latency_sample_count,
        final_frame_verified,
        verdict: "fail".to_string(),
        failures,
    }
}

/// Named nodes of the final snapshot as baseline boxes,
/// document order, duplicates preserved. Dropping a
/// duplicate role+name here would hide it from
/// [`layout_box_accuracy`], whose extra-box penalty
/// would then never fire for a real page that grew a
/// second identical control (Dot #90 loop 2 P2-01).
/// More named boxes than [`MAX_BASELINE_BOXES`] is an
/// explicit error, never a silent prefix truncation
/// (Dot #90 loop 1 P2-02): comparing only the first 64
/// boxes would report accuracy for a page it did not
/// fully measure.
fn snapshot_boxes(snapshot: &ObservedSnapshot) -> Result<Vec<ExpectedBox>, String> {
    let mut boxes: Vec<ExpectedBox> = Vec::new();
    for node in &snapshot.nodes {
        let node_name = node.name.as_untrusted_str().trim();
        if node_name.is_empty() {
            continue;
        }
        let role = role_name(node.role);
        if boxes.len() >= MAX_BASELINE_BOXES {
            return Err(format!(
                "snapshot holds more than {MAX_BASELINE_BOXES} named layout boxes; refusing to truncate the baseline comparison"
            ));
        }
        boxes.push(ExpectedBox {
            role: role.to_string(),
            name: node_name.to_string(),
            x: round4(f64::from(node.bounds.x)),
            y: round4(f64::from(node.bounds.y)),
            width: round4(f64::from(node.bounds.width)),
            height: round4(f64::from(node.bounds.height)),
        });
    }
    Ok(boxes)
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
    let snapshot = client.snapshot(false).await.map_err(|_| {
        debug_log("step snapshot failed");
        "snapshot before step failed".to_string()
    })?;
    verify_snapshot_viewport(&snapshot, task)?;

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
            visible,
            value_equals,
            focused,
            disabled,
            checked,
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
                    if let Some(want) = visible {
                        let is_visible = node.visibility == VisibilityState::Visible;
                        if is_visible != *want {
                            return Err(format!("node visible={is_visible} but expected {want}"));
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
                    if let Some(want) = checked {
                        if node.checked != Some(*want) {
                            return Err(format!(
                                "node checked={:?} but expected {want}",
                                node.checked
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
                .map_err(|_| {
                    debug_log("capture step failed");
                    "verified capture failed".to_string()
                })?;
            verify_frame_viewport(&frame, task)?;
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
        CorpusStep::ScrollIntoView {
            role,
            name,
            block,
            inline,
            expect,
        } => {
            let Some(node) = find_node(&snapshot, *role, name)? else {
                return verify_absent(expect);
            };
            let action = AgentAction::ScrollIntoView {
                node_id: node.id,
                block: *block,
                inline: *inline,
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
        CorpusStep::SelectOption {
            role,
            name,
            option_value,
            expect,
            confirm,
        } => {
            let Some(node) = find_node(&snapshot, *role, name)? else {
                return verify_absent(expect);
            };
            let action = AgentAction::SelectOption {
                node_id: node.id,
                option_value: option_value.clone(),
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
        CorpusStep::PressKey {
            key,
            expect,
            confirm,
        } => {
            let key = match key.as_str() {
                "tab" => KeyboardKey::Tab,
                "shift_tab" => KeyboardKey::ShiftTab,
                "enter" => KeyboardKey::Enter,
                "space" => KeyboardKey::Space,
                _ => KeyboardKey::Escape,
            };
            dispatch_step_action(
                client,
                policy,
                confirm_state,
                actions,
                snapshot.epochs(),
                AgentAction::PressKey { key },
                expect,
                *confirm,
            )
            .await
        }
        CorpusStep::History {
            direction,
            expect,
            confirm,
        } => {
            let prompts_before = set_confirm(confirm_state, *confirm);
            *actions += 1;
            let result = match direction.as_str() {
                "back" => client.go_back(policy).await,
                "forward" => client.go_forward(policy).await,
                _ => client.reload(policy, false).await,
            };
            let prompts_after = reset_confirm(confirm_state);
            verify_action_result(&result, expect, *confirm, prompts_before, prompts_after)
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
    state.next_decision = confirm.map(|mode| mode == ConfirmMode::Approve);
    state.prompts
}

fn reset_confirm(confirm_state: &Arc<StdMutex<ConfirmState>>) -> usize {
    let mut state = confirm_state.lock().expect("confirm state lock");
    state.next_decision = None;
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
    fn task_parser_scroll_into_view_alignment_defaults_and_validation() {
        let task = parse_task(&task_json(
            r#"[
                {"kind":"scroll_into_view","role":"button","name":"Fictional deep"},
                {"kind":"scroll_into_view","role":"button","name":"Fictional deep","block":"center","inline":"end"},
                {"kind":"expect_node","role":"button","name":"Fictional deep","actionable":true,"visible":true,"focused":false}
            ]"#,
        ))
        .expect("scroll_into_view steps parse");
        assert!(matches!(
            task.steps[0],
            CorpusStep::ScrollIntoView {
                block: ScrollAlignment::Nearest,
                inline: ScrollAlignment::Nearest,
                ..
            }
        ));
        assert!(matches!(
            task.steps[1],
            CorpusStep::ScrollIntoView {
                block: ScrollAlignment::Center,
                inline: ScrollAlignment::End,
                ..
            }
        ));
        // Unknown alignment spelling and unknown fields
        // refuse at parse time, never silently default.
        assert!(parse_task(&task_json(
            r#"[{"kind":"scroll_into_view","role":"button","name":"Fictional deep","block":"middle"}]"#
        ))
        .is_err());
        let err = parse_task(&task_json(
            r#"[{"kind":"scroll_into_view","role":"button","name":"Fictional deep","behavior":"smooth"}]"#,
        ))
        .unwrap_err();
        assert!(err.contains("unknown field"), "{err}");
    }

    #[test]
    fn final_frame_verification_and_compare_gate() {
        use ipc_proto::types::{FrameOrigin, LayoutPaintEpoch, OriginSet, TaintFlags};
        // verify_final_frame: every leg must hold.
        let task: CorpusTask = serde_json::from_str(&task_json(
            r#"[{"kind":"observe","present":["Fictional"]}]"#,
        ))
        .expect("task parses");
        let snapshot = ObservedSnapshot {
            snapshot: ipc_proto::types::SemanticSnapshot {
                epoch: DomEpoch(5),
                url: "http://127.0.0.1:49152/page.html".to_string(),
                title: ipc_proto::types::TaintedText::from_untrusted("Fictional".to_string()),
                viewport: ipc_proto::types::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 800.0,
                    height: 600.0,
                },
                scroll_offset: (0.0, 0.0),
                nodes: Vec::new(),
                has_opaque_canvas_or_webgl: false,
            },
            layout_epoch: LayoutPaintEpoch(9),
            content_valid: true,
            readonly_nodes: Vec::new(),
            form_actions: Vec::new(),
            form_post_bodies: Vec::new(),
            form_post_field_lens: Vec::new(),
            link_destinations: Vec::new(),
        };
        let primary = FrameOrigin::Tuple("http://127.0.0.1:49152".to_string());
        let provenance = FrameProvenance {
            dom_epoch: DomEpoch(5),
            layout_paint_epoch: LayoutPaintEpoch(9),
            origin_set: OriginSet::canonical(vec![primary.clone()]),
            primary_origin: primary,
            taint_flags: TaintFlags::NONE,
            redacted_regions: Vec::new(),
            viewport_width: 800,
            viewport_height: 600,
        };
        assert!(verify_final_frame(
            Some(&provenance),
            DomEpoch(5),
            &snapshot,
            &task,
            true
        ));
        // Missing provenance, epoch drift, viewport drift,
        // and a nondeterministic recapture each fail.
        assert!(!verify_final_frame(
            None,
            DomEpoch(5),
            &snapshot,
            &task,
            true
        ));
        assert!(!verify_final_frame(
            Some(&provenance),
            DomEpoch(6),
            &snapshot,
            &task,
            true
        ));
        let mut drifted = provenance.clone();
        drifted.layout_paint_epoch = LayoutPaintEpoch(10);
        assert!(!verify_final_frame(
            Some(&drifted),
            DomEpoch(5),
            &snapshot,
            &task,
            true
        ));
        let mut wrong_viewport = provenance.clone();
        wrong_viewport.viewport_width = 920;
        assert!(!verify_final_frame(
            Some(&wrong_viewport),
            DomEpoch(5),
            &snapshot,
            &task,
            true
        ));
        assert!(!verify_final_frame(
            Some(&provenance),
            DomEpoch(5),
            &snapshot,
            &task,
            false
        ));

        // Compare gate: unverified actual fails even with
        // a matching sha; a baseline recorded unverified
        // mismatches; build profile / sample count never
        // gate (debug and release share one baseline).
        let actual = scorecard();
        let baseline = actual.to_baseline(one_box());
        assert!(baseline.final_frame_verified);
        let mut unverified = actual.clone();
        unverified.final_frame_verified = false;
        let problems = compare_to_baseline(&unverified, &baseline);
        assert!(
            problems.iter().any(|p| p.contains("not visually verified")),
            "{problems:?}"
        );
        let mut stale_baseline = baseline.clone();
        stale_baseline.final_frame_verified = false;
        let problems = compare_to_baseline(&actual, &stale_baseline);
        assert!(
            problems.iter().any(|p| p.contains("final_frame_verified")),
            "{problems:?}"
        );
        let mut release = actual.clone();
        release.build_profile = "release".to_string();
        release.latency_sample_count = 50;
        assert!(compare_to_baseline(&release, &baseline).is_empty());
        assert!(matches!(build_profile(), "debug" | "release"));
        // Pre-ADR-0083 baselines (no field) read verified.
        let json = serde_json::to_string(&baseline)
            .expect("baseline json")
            .replace("\"final_frame_verified\":true,", "");
        let read: CorpusBaseline = serde_json::from_str(&json).expect("old baseline reads");
        assert!(read.final_frame_verified);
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
    fn sanitizer_refuses_prefilled_password_value() {
        // Any attribute order / quote style with a
        // non-empty value refuses (ADR-0111).
        for page in [
            "<h1>Fictional login</h1><input type=\"password\" value=\"fictional-prefill\">",
            "<h1>Fictional login</h1><input value='fictional-prefill' type='password'>",
            "<h1>Fictional login</h1><input type = password value = fictional-prefill>",
            // Dot #188 P2 bypass shapes: quoted `>` before
            // the credential attributes, duplicate type
            // shadowing, entity-encoded type, padded type.
            "<h1>Fictional login</h1><input title=\"a>b\" type=\"password\" value=\"fictional-prefill\">",
            "<h1>Fictional login</h1><input type=\"text\" type=\"password\" value=\"fictional-prefill\">",
            "<h1>Fictional login</h1><input type=\"pass&#119;ord\" value=\"fictional-prefill\">",
            "<h1>Fictional login</h1><input type=\" password \" value=\"fictional-prefill\">",
            "<h1>Fictional login</h1><input/type=\"password\" value=\"fictional-prefill\">",
        ] {
            let rules = sanitize_one("login-post/page.html", "html", page);
            assert!(
                rules.contains(&"prefilled_password_value"),
                "{page}: {rules:?}"
            );
        }
        // Empty/absent value and non-password values pass.
        for page in [
            "<h1>Fictional login</h1><input type=\"password\" value=\"\">",
            "<h1>Fictional login</h1><input type=\"password\">",
            "<h1>Fictional login</h1><input type=\"text\" value=\"fictional-user\">",
            "<h1>Fictional login</h1><input data-type=\"password\" value=\"fictional-user\">",
        ] {
            let rules = sanitize_one("login-post/page.html", "html", page);
            assert!(
                !rules.contains(&"prefilled_password_value"),
                "{page}: {rules:?}"
            );
        }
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
            initial_to_final_png_change_percent: 1.25,
            layout_box_accuracy_percent: 100.0,
            layout_box_max_delta_px: 0.0,
            taint_flags: vec!["region_redacted".to_string()],
            redactions: 1,
            capture_latency_p95_ms: 3.0,
            hit_test_latency_p95_ms: 1.0,
            build_profile: build_profile().to_string(),
            latency_sample_count: 10,
            final_frame_verified: true,
            verdict: "pass".to_string(),
            failures: Vec::new(),
        }
    }

    fn one_box() -> Vec<ExpectedBox> {
        vec![ExpectedBox {
            role: "button".into(),
            name: "Go".into(),
            x: 10.0,
            y: 20.0,
            width: 100.0,
            height: 40.0,
        }]
    }

    #[test]
    fn baseline_compare_is_bidirectional_and_ignores_latency() {
        let actual = scorecard();
        let baseline = actual.to_baseline(one_box());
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
    fn initial_to_final_png_change_is_range_gated_and_old_name_reads() {
        // Gemini slice 2: 17.6563% at score 100 is the
        // task-visible initial-to-final change, gated by
        // exact baseline value — not a regression signal.
        // Out-of-range/sentinel values fail outright.
        let mut actual = scorecard();
        actual.initial_to_final_png_change_percent = 17.6563;
        let baseline = actual.to_baseline(one_box());
        assert!(compare_to_baseline(&actual, &baseline).is_empty());
        actual.initial_to_final_png_change_percent = -1.0;
        let problems = compare_to_baseline(&actual, &baseline);
        assert!(
            problems.iter().any(|p| p.contains("outside 0..=100")),
            "{problems:?}"
        );
        // Baselines written under the old ambiguous name
        // still deserialize.
        let json = serde_json::to_string(&baseline)
            .expect("baseline json")
            .replace("initial_to_final_png_change_percent", "png_diff_percent");
        let read: CorpusBaseline = serde_json::from_str(&json).expect("old-name baseline reads");
        assert_eq!(read.initial_to_final_png_change_percent, 17.6563);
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
    fn latency_budget_gates_only_when_set() {
        // ADR-0087: unset budgets never fail (debug/local
        // reporting), a set budget fails only its own
        // metric and names fixture, actual, and budget,
        // and exactly-at-budget passes (the gate is a
        // regression tripwire, not a target).
        assert!(latency_budget_failures("sample", 999.0, 999.0, None, None).is_empty());
        assert!(latency_budget_failures("sample", 400.0, 25.0, Some(400.0), Some(25.0)).is_empty());
        let capture = latency_budget_failures("sample", 400.01, 1.0, Some(400.0), Some(25.0));
        assert_eq!(capture.len(), 1, "{capture:?}");
        assert!(capture[0].contains("capture p95 400.01ms"), "{capture:?}");
        assert!(capture[0].contains("400.00ms budget"), "{capture:?}");
        let hit = latency_budget_failures("sample", 1.0, 41.2, Some(400.0), Some(25.0));
        assert_eq!(hit.len(), 1, "{hit:?}");
        assert!(hit[0].contains("hit-test p95 41.20ms"), "{hit:?}");
        // No samples taken (0.0) is a sampling failure
        // elsewhere, never a budget breach.
        assert!(latency_budget_failures("sample", 0.0, 0.0, Some(400.0), Some(25.0)).is_empty());
    }

    #[test]
    fn sanitizer_rejects_encoded_and_dynamic_external_urls() {
        // Dot #90 loop 1 P2-01: entity, percent, JS-escape,
        // and string-concat spellings of an external URL
        // must refuse, as must dynamic network APIs and
        // userinfo confusion. (The runtime guard is the
        // backstop; the static gate must not claim clean.)
        for page in [
            "<p>Fictional</p><a href=\"&#104;ttps://example.com/\">x</a>",
            "<p>Fictional</p><a href=\"https&colon;//example.com/\">x</a>",
            "<p>Fictional</p><a href=\"%68%74%74%70%73://example.com/\">x</a>",
            "<p>Fictional</p><script>var u='\\x68ttps://example.com/';</script>",
            "<p>Fictional</p><script>var u='htt'+'ps://example.com/';</script>",
            "<p>Fictional</p><a href=\"http://127.0.0.1@example.com/\">x</a>",
            "<p>Fictional</p><script>location.assign('https://example.com/');</script>",
        ] {
            let rules = sanitize_one("x/page.html", "html", page);
            assert!(rules.contains(&"external_url"), "{page}: {rules:?}");
        }
        for page in [
            "<p>Fictional</p><script>fetch('/local.html');</script>",
            "<p>Fictional</p><script>location.replace('local.html');</script>",
            "<p>Fictional</p><script>location = 'local.html';</script>",
            "<p>Fictional</p><script>window.open('local.html');</script>",
            "<p>Fictional</p><meta http-equiv=\"refresh\" content=\"0;url=local.html\">",
            "<p>Fictional</p><form action=\"http://127.0.0.1:9/submit\"></form>",
        ] {
            let rules = sanitize_one("x/page.html", "html", page);
            assert!(
                rules.contains(&"dynamic_network_api") || rules.contains(&"subresource_reference"),
                "{page}: {rules:?}"
            );
        }
        for page in [
            "<p>Fictional</p><script>location.assign('local.html');</script>",
            "<p>Fictional</p><script>location.href = 'local.html';</script>",
        ] {
            assert!(
                sanitize_one("x/page.html", "html", page).is_empty(),
                "{page}"
            );
        }
        // Loopback spelling validation: userinfo, bad
        // ports, and encoded hosts are not loopback URLs.
        assert!(is_loopback_http_url("http://127.0.0.1:49152/page.html"));
        assert!(!is_loopback_http_url("http://user@127.0.0.1:49152/"));
        assert!(!is_loopback_http_url("http://127.0.0.1:99999/"));
        assert!(!is_loopback_http_url("http://127.0.0.1:abc/"));
        assert!(!is_loopback_http_url("http://%31%32%37.0.0.1/"));
    }

    #[test]
    fn layout_box_accuracy_extra_duplicate_and_empty_lower_score() {
        // Dot #90 loop 1 P2-02.
        let expected = one_box();
        let mut with_extra = expected.clone();
        with_extra.push(ExpectedBox {
            role: "link".into(),
            name: "Surprise".into(),
            x: 0.0,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        });
        let (accuracy, delta) = layout_box_accuracy(&with_extra, &expected);
        assert_eq!(accuracy, 50.0, "extra box must lower accuracy");
        assert_eq!(delta, 4096.0);

        let mut with_duplicate = expected.clone();
        with_duplicate.push(expected[0].clone());
        let (accuracy, _) = layout_box_accuracy(&with_duplicate, &expected);
        assert_eq!(accuracy, 50.0, "duplicate box must lower accuracy");

        let (accuracy, delta) = layout_box_accuracy(&[], &[]);
        assert_eq!(accuracy, 0.0, "empty expected is not 100%");
        assert_eq!(delta, 4096.0);
        let (accuracy, _) = layout_box_accuracy(&expected, &[]);
        assert_eq!(accuracy, 0.0);
    }

    #[test]
    fn baseline_compare_gates_max_delta_and_empty_boxes() {
        // Dot #90 loop 1 P2-02: delta drift inside the
        // tolerance and delta beyond it both fail; an
        // empty expected set fails.
        let mut actual = scorecard();
        let baseline = actual.to_baseline(one_box());

        actual.layout_box_max_delta_px = 1.5;
        let problems = compare_to_baseline(&actual, &baseline);
        assert!(
            problems.iter().any(|p| p.contains("max_delta")),
            "{problems:?}"
        );

        actual.layout_box_max_delta_px = 4096.0;
        actual.layout_box_accuracy_percent = 50.0;
        let problems = compare_to_baseline(&actual, &baseline);
        assert!(
            problems.iter().any(|p| p.contains("exceeds")),
            "{problems:?}"
        );

        let empty_baseline = scorecard().to_baseline(Vec::new());
        let problems = compare_to_baseline(&scorecard(), &empty_baseline);
        assert!(problems.iter().any(|p| p.contains("empty")), "{problems:?}");
    }

    #[test]
    fn corpus_caps_bind_during_enumeration_and_reads() {
        // Dot #90 loop 1 P2-03: 33 files in one fixture
        // refuse with the per-fixture cap; an oversized
        // file refuses the capped read.
        let dir = std::env::temp_dir().join(format!("corpus_caps_{}", std::process::id()));
        let fixture = dir.join("fixture");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&fixture).expect("mkdir");
        for i in 0..=MAX_FIXTURE_FILES {
            std::fs::write(fixture.join(format!("page{i}.html")), "<p>Fictional</p>")
                .expect("write fixture file");
        }
        let violations = sanitize_corpus_dir(&dir);
        assert!(
            violations
                .iter()
                .any(|v| v.rule == "fixture_too_many_files"),
            "{violations:?}"
        );
        let big = fixture.join("big.html");
        std::fs::write(&big, vec![b'x'; (MAX_CORPUS_FILE_BYTES + 1) as usize])
            .expect("write big file");
        assert!(read_file_capped(&big, MAX_CORPUS_FILE_BYTES).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_boxes_truncation_is_explicit_failure() {
        // Dot #90 loop 1 P2-02: >64 named boxes refuse
        // instead of comparing a silent prefix.
        use ipc_proto::types::{
            AgentNodeId, DomEpoch, LayoutPaintEpoch, Rect, SemanticNode, SemanticSnapshot,
            TaintedText, VisibilityState,
        };
        let nodes = (0..=MAX_BASELINE_BOXES)
            .map(|i| SemanticNode {
                id: AgentNodeId(i as u32 + 1),
                parent: None,
                role: SemanticRole::Button,
                name: TaintedText::from_untrusted(format!("Fictional {i}")),
                value: None,
                href: None,
                bounds: Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 10.0,
                    height: 10.0,
                },
                visibility: VisibilityState::Visible,
                interactive: true,
                disabled: false,
                focused: false,
                checked: None,
                actionable: true,
                occluded_by: None,
            })
            .collect();
        let snapshot = ObservedSnapshot {
            snapshot: SemanticSnapshot {
                epoch: DomEpoch(1),
                url: "http://127.0.0.1:49152/page.html".to_string(),
                title: TaintedText::from_untrusted("Fictional".to_string()),
                viewport: Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 800.0,
                    height: 600.0,
                },
                scroll_offset: (0.0, 0.0),
                nodes,
                has_opaque_canvas_or_webgl: false,
            },
            layout_epoch: LayoutPaintEpoch(1),
            content_valid: true,
            readonly_nodes: Vec::new(),
            form_actions: Vec::new(),
            form_post_bodies: Vec::new(),
            form_post_field_lens: Vec::new(),
            link_destinations: Vec::new(),
        };
        let err = snapshot_boxes(&snapshot).expect_err("65 boxes must refuse");
        assert!(err.contains("truncate"), "{err}");

        // Viewport binding (P2-04): the same snapshot
        // verifies against an 800x600 task and refuses a
        // different task viewport.
        let task: CorpusTask = serde_json::from_str(&task_json(
            r#"[{"kind":"observe","present":["Fictional"]}]"#,
        ))
        .expect("task parses");
        assert!(verify_snapshot_viewport(&snapshot, &task).is_ok());
        let mut other = task.clone();
        other.viewport.width = 920;
        other.viewport.height = 760;
        assert!(verify_snapshot_viewport(&snapshot, &other).is_err());
    }

    #[test]
    fn percent_decode_lossy_utf8_boundary_does_not_panic() {
        // Dot #90 loop 2 P2-02: "%" followed by a
        // multi-byte character used to slice the &str
        // mid-character and panic the sanitizer.
        assert_eq!(percent_decode_lossy("100%\u{20ac}"), "100%\u{20ac}");
        assert_eq!(percent_decode_lossy("%41\u{20ac}"), "A\u{20ac}");
        assert_eq!(percent_decode_lossy("%e2%82%ac"), "\u{20ac}");
        assert_eq!(percent_decode_lossy("100%"), "100%");
        assert_eq!(percent_decode_lossy("%zz"), "%zz");
        // The full scan decode must survive it too.
        assert!(decode_for_scan("price 100%\u{20ac} fictional").contains("100%"));
    }

    #[test]
    fn read_file_capped_refuses_non_regular_file() {
        // Dot #90 loop 2 P2-03: directories and devices
        // report a small metadata length; only regular
        // files may be read.
        let dir = std::env::temp_dir().join(format!("corpus_regular_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        assert!(read_file_capped(&dir, MAX_CORPUS_FILE_BYTES).is_err());
        #[cfg(unix)]
        assert!(read_file_capped(Path::new("/dev/null"), MAX_CORPUS_FILE_BYTES).is_err());
        let file = dir.join("page.html");
        std::fs::write(&file, b"<p>Fictional</p>").expect("write regular file");
        assert_eq!(
            read_file_capped(&file, MAX_CORPUS_FILE_BYTES).expect("regular file reads"),
            b"<p>Fictional</p>"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_boxes_preserves_duplicates_for_accuracy() {
        // Dot #90 loop 2 P2-01: a duplicate role+name
        // must reach layout_box_accuracy as an extra
        // box, not be dropped by snapshot_boxes.
        use ipc_proto::types::{
            AgentNodeId, DomEpoch, LayoutPaintEpoch, Rect, SemanticNode, SemanticSnapshot,
            TaintedText, VisibilityState,
        };
        let node = |id: u32, name: &str, x: f32| SemanticNode {
            id: AgentNodeId(id),
            parent: None,
            role: SemanticRole::Button,
            name: TaintedText::from_untrusted(name.to_string()),
            value: None,
            href: None,
            bounds: Rect {
                x,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            },
            visibility: VisibilityState::Visible,
            interactive: true,
            disabled: false,
            focused: false,
            checked: None,
            actionable: true,
            occluded_by: None,
        };
        let snapshot = ObservedSnapshot {
            snapshot: SemanticSnapshot {
                epoch: DomEpoch(1),
                url: "http://127.0.0.1:49152/page.html".to_string(),
                title: TaintedText::from_untrusted("Fictional".to_string()),
                viewport: Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 800.0,
                    height: 600.0,
                },
                scroll_offset: (0.0, 0.0),
                nodes: vec![
                    node(1, "Fictional save", 0.0),
                    node(2, "Fictional save", 100.0),
                    node(3, "Fictional cancel", 200.0),
                ],
                has_opaque_canvas_or_webgl: false,
            },
            layout_epoch: LayoutPaintEpoch(1),
            content_valid: true,
            readonly_nodes: Vec::new(),
            form_actions: Vec::new(),
            form_post_bodies: Vec::new(),
            form_post_field_lens: Vec::new(),
            link_destinations: Vec::new(),
        };
        let boxes = snapshot_boxes(&snapshot).expect("boxes extract");
        assert_eq!(boxes.len(), 3, "duplicate box must be preserved");
        let expected = vec![boxes[0].clone(), boxes[2].clone()];
        let (accuracy, delta) = layout_box_accuracy(&boxes, &expected);
        assert!(
            accuracy < 100.0,
            "duplicate must lower accuracy: {accuracy}"
        );
        assert_eq!(delta, 4096.0);
    }

    #[test]
    fn confirmation_decision_is_one_shot() {
        // Dot #90 loop 2 P3: a declared approve answers
        // exactly one prompt; a second prompt in the
        // same step falls back to the default reject.
        let mut state = ConfirmState {
            next_decision: Some(true),
            prompts: 0,
        };
        assert!(answer_prompt(&mut state));
        assert!(!answer_prompt(&mut state));
        assert_eq!(state.prompts, 2);
        let mut rejected = ConfirmState {
            next_decision: Some(false),
            prompts: 0,
        };
        assert!(!answer_prompt(&mut rejected));
        assert!(!answer_prompt(&mut rejected));
    }

    #[test]
    fn shm_guard_removes_directory_on_drop() {
        // Dot #90 loop 1 P2-03: timeout-drop cleanup.
        let dir = std::env::temp_dir().join(format!("corpus_shm_guard_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("frame.rgba"), b"x").expect("write frame");
        drop(ShmDirGuard(dir.clone()));
        assert!(!dir.exists(), "guard drop must remove the shm dir");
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
            (5..=MAX_CORPUS_FIXTURES).contains(&fixtures.len()),
            "corpus must hold 5-{MAX_CORPUS_FIXTURES} fixtures, found {}",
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
                        | CorpusStep::ScrollIntoView { expect, .. }
                        | CorpusStep::SelectOption { expect, .. }
                        | CorpusStep::PressKey { expect, .. }
                        | CorpusStep::History { expect, .. }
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
