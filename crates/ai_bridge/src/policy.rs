use ipc_proto::messages::{
    valid_page_navigation_target, AgentAction, KeyboardKey, NavigationGate, PageNavigationKind,
    MAX_HISTORY_URL_BYTES,
};
use ipc_proto::types::{
    AgentNodeId, DomEpoch, FrameOrigin, FrameProvenance, LayoutPaintEpoch, ObservedSnapshot,
    ProvenanceError, SemanticNode, SemanticRole, SemanticSnapshot, SnapshotEpochs, TaintedText,
    VisibilityState,
};
use std::collections::{HashMap, HashSet};
use url::Url;

use crate::audit::{ApprovalSource, AuditLog, AuditOutcome, ConfirmationApprover};

/// Encoded length of `text` under
/// `application/x-www-form-urlencoded` (space -> `+`,
/// alphanumerics and `* - . _` literal, else `%XX`) —
/// byte-identical to `dom_css`'s submission encoder,
/// so policy can bound the final GET query a
/// TypeText+Enter will submit (Dot #107 loop2 P2).
fn form_urlencode_len(text: &str) -> usize {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' | b' ' => 1,
            _ => 3,
        })
        .sum()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    AutoAllow,
    RequireConfirmation(ApprovalRequest),
    HardDeny(PolicyViolation),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    /// Bound to exact DOM epoch + target so an approval cannot be replayed after mutation.
    pub approval_key: ApprovalKey,
    pub summary: String,
    pub reasons: Vec<RiskReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ApprovalKey {
    pub epoch: DomEpoch,
    /// Layout/paint half of the approval binding: an
    /// approval granted before a scroll/resize/reflow must
    /// not replay against moved geometry (ADR-0070).
    pub layout_epoch: LayoutPaintEpoch,
    pub target_node: Option<AgentNodeId>,
    pub action_kind: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RiskReason {
    HighImpactButtonLabel(String),
    FormSubmission,
    CrossOriginNavigation {
        from_origin: String,
        to_origin: String,
    },
    SuspectedUrlExfiltration {
        query_len: usize,
    },
    /// Cross-origin POST body over the unconfirmed
    /// limit (ADR-0085): the body is the payload a
    /// long GET query would be, so it confirms the
    /// same way, with its exact encoded length.
    SuspectedFormDataExfiltration {
        body_len: usize,
    },
    SensitiveTextPayload,
    OpaqueCanvasInteraction,
    PartiallyOccludedTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyViolation {
    #[error("forbidden URL scheme: {0}")]
    ForbiddenScheme(String),
    #[error("origin is explicitly blocked by policy: {0}")]
    BlockedOrigin(String),
    /// Offline-corpus mode (ADR-0074, Dot #90 loop 1
    /// P2-01): the session is restricted to one fixture
    /// origin; navigation or a link click leaving it
    /// hard-denies — no confirmation can approve it, so
    /// an operator/auto-approve path cannot turn the
    /// benchmark into an outbound fetch. The renderer
    /// network guard enforces the same bound again at
    /// fetch time for JS/form/redirect navigation.
    #[error("restricted offline session: navigation leaves the fixture origin")]
    RestrictedOrigin,
    /// Encoded POST body over the hard cap
    /// (ADR-0085): refused before IPC, no
    /// confirmation can approve it, and the renderer
    /// and net client enforce the same cap again.
    /// Lengths only — no field values in the error.
    #[error("form POST body {body_len} bytes exceeds the {max} byte cap")]
    FormBodyTooLarge { body_len: usize, max: usize },
    /// Page-authored form action carrying userinfo
    /// (ADR-0085): credentials embedded by the page
    /// must never ride a submission, same-origin or
    /// not. No URL rides the error.
    #[error("form destination URL must not carry userinfo")]
    UserinfoInFormDestination,
    /// History traversal/reload target carrying userinfo
    /// (ADR-0088): pushState can never mint one, and a
    /// navigation entry that somehow carries embedded
    /// credentials must not be replayed by traversal.
    /// No URL rides the error.
    #[error("history target URL must not carry userinfo")]
    UserinfoInHistoryTarget,
    #[error("invalid or over-cap page navigation URL")]
    InvalidPageNavigationUrl,
    #[error("page navigation target URL must not carry userinfo")]
    UserinfoInPageNavigationTarget,
    /// Agent Navigate target carrying userinfo (#138):
    /// embedded credentials are authority the page or
    /// model must never supply, on any navigation path
    /// — the same rule form/history/page navigation
    /// already enforce. No URL rides the error.
    #[error("navigate target URL must not carry userinfo")]
    UserinfoInNavigateTarget,
    /// Page-authored link destination carrying
    /// userinfo (#138): a same-origin spelling with
    /// embedded credentials must not auto-allow just
    /// because the origin matches.
    #[error("link destination URL must not carry userinfo")]
    UserinfoInLinkDestination,
    #[error("agent cannot read or type into password fields (node #{0})")]
    PasswordFieldForbidden(u32),
    /// `TypeText` into a readonly input/textarea
    /// (ADR-0073): hard-deny before IPC, mirroring the
    /// renderer's `NodeReadOnly`. Click/focus on the same
    /// node are not denied by this rule.
    #[error("target node #{0} is readonly; typing is refused")]
    ReadOnlyField(u32),
    #[error("target node #{0} missing from current verified snapshot")]
    UnknownNode(u32),
    #[error("target node #{0} is not interactive, disabled, or occluded")]
    NonActionableTarget(u32),
    #[error("snapshot epoch mismatch: action={action}, latest={latest}")]
    StaleSnapshotEpoch { action: u64, latest: u64 },
    #[error("layout/paint epoch mismatch: action={action}, latest={latest}")]
    StaleLayoutPaintEpoch { action: u64, latest: u64 },
    #[error("snapshot content invalidated at epoch pair dom={dom} layout={layout}; re-observe")]
    SnapshotContentInvalidated { dom: u64, layout: u64 },
    #[error("per-turn agent action limit ({0}) exceeded")]
    ActionBudgetExceeded(u32),
    #[error("capture viewport {0}x{1} exceeds the raster caps")]
    CaptureViewportTooLarge(u32, u32),
    /// Frame provenance is internally inconsistent
    /// (ADR-0072): forged or version-skewed metadata is
    /// refused, never repaired. The reason is an enum —
    /// no origin/rect/page text rides the error.
    #[error("frame provenance inconsistent: {0}")]
    FrameProvenanceInconsistent(ProvenanceError),
    /// The frame's primary origin is neither the snapshot
    /// origin at capture request, nor the task origin,
    /// nor allow-listed (or is block-listed). No origin
    /// string in the error: origins are host-only.
    #[error("frame origin is not allowed for this task")]
    FrameOriginNotAllowed,
    /// Redacted regions cover more than half the
    /// viewport (ADR-0072): the frame is both useless
    /// and suspicious, so it is refused whole instead of
    /// handed over half-black.
    #[error("frame redaction covers {redacted_px} of {viewport_px} viewport px")]
    FrameRedactionTooLarge { redacted_px: u64, viewport_px: u64 },
}

#[derive(Debug, Clone)]
pub struct SessionPolicy {
    pub task_origin: Option<String>,
    pub allowed_origins: HashSet<String>,
    pub blocked_origins: HashSet<String>,
    /// Offline-corpus restriction: when set, only this
    /// exact origin may be navigated to or clicked
    /// through to (hard deny otherwise, confirmation
    /// cannot override). `None` in normal sessions.
    pub restricted_origin: Option<String>,
    pub max_actions_per_turn: u32,
    pub max_unconfirmed_query_len: usize,
    pub high_impact_keywords: Vec<String>,
}

impl SessionPolicy {
    /// Shell-owner grant (#138, Dot #167 P1): record
    /// the origin of a start URL the operator
    /// themselves supplied (e.g. typed in the GUI
    /// panel) as pre-approved. This is the separate,
    /// independently-authorized record a delegation
    /// ceiling may draw from — a task's own
    /// `start_url` field never grants anything.
    /// Non-http(s) or userinfo spellings grant
    /// nothing.
    pub fn allow_operator_start_origin(&mut self, raw_url: &str) {
        if let Ok(parsed) = Url::parse(raw_url) {
            if matches!(parsed.scheme(), "http" | "https")
                && parsed.username().is_empty()
                && parsed.password().is_none()
            {
                self.allowed_origins
                    .insert(parsed.origin().ascii_serialization());
            }
        }
    }
}

impl Default for SessionPolicy {
    fn default() -> Self {
        Self {
            task_origin: None,
            allowed_origins: HashSet::new(),
            blocked_origins: HashSet::new(),
            restricted_origin: None,
            max_actions_per_turn: 25,
            max_unconfirmed_query_len: 256,
            high_impact_keywords: [
                "pay",
                "purchase",
                "buy",
                "checkout",
                "place order",
                "confirm order",
                "transfer",
                "wire",
                "delete",
                "remove",
                "destroy",
                "revoke",
                "grant",
                "authorize",
                "approve",
                "send",
                "post",
                "publish",
                "submit",
                "upload",
                "download",
                "install",
                "sign in",
                "log in",
                "reset password",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        }
    }
}

pub(crate) fn agent_action_kind(action: &AgentAction) -> &'static str {
    match action {
        AgentAction::Click { .. } => "click",
        AgentAction::TypeText { .. } => "type_text",
        AgentAction::SelectOption { .. } => "select_option",
        AgentAction::ScrollToNode { .. } => "scroll_to_node",
        AgentAction::ScrollIntoView { .. } => "scroll_into_view",
        AgentAction::ScrollContainer { .. } => "scroll_container",
        AgentAction::Focus { .. } => "focus",
        AgentAction::ScrollBy { .. } => "scroll_by",
        AgentAction::PressKey { .. } => "press_key",
    }
}

pub struct PolicyEngine {
    audit: AuditLog,
    approver: ConfirmationApprover,
    policy: SessionPolicy,
    actions_this_turn: u32,
    granted_approvals: HashSet<ApprovalKey>,
}

/// Policy-only snapshot sidecars (ADR-0073/0082):
/// readonly ids, final GET submission URLs, and
/// whole link hrefs, bundled so the evaluation
/// entry points stay one argument wide.
struct SnapshotSidecars<'a> {
    readonly_nodes: &'a [AgentNodeId],
    form_actions: &'a [(AgentNodeId, TaintedText)],
    form_post_bodies: &'a [(AgentNodeId, usize)],
    form_post_field_lens: &'a [(AgentNodeId, usize)],
    link_destinations: &'a [(AgentNodeId, TaintedText)],
}

impl PolicyEngine {
    pub fn new(policy: SessionPolicy) -> Self {
        Self {
            policy,
            actions_this_turn: 0,
            granted_approvals: HashSet::new(),
            audit: AuditLog::default(),
            approver: ConfirmationApprover::default(),
        }
    }

    pub fn set_audit_context(&mut self, log: AuditLog, approver: ConfirmationApprover) {
        self.audit = log;
        self.approver = approver;
    }

    pub fn audit_log(&self) -> AuditLog {
        self.audit.clone()
    }

    pub(crate) fn record_audit(
        &self,
        source: ApprovalSource,
        outcome: AuditOutcome,
        kind: &'static str,
    ) {
        self.audit.record(source, outcome, kind);
    }

    pub(crate) fn record_confirmation(&self, outcome: AuditOutcome, kind: &'static str) {
        self.record_audit(self.approver.source(), outcome, kind);
    }

    pub fn reset_turn_budget(&mut self) {
        self.actions_this_turn = 0;
        self.granted_approvals.clear();
    }

    /// Issue the redirect-hop gate (ADR-0084) bound
    /// to this session policy and the document the
    /// navigation leaves: blocked origins hard-deny
    /// every hop, approved origins are the from/task/
    /// allowed set (the initial destination origin is
    /// approved implicitly by the net client, since
    /// policy already gated that destination), and a
    /// restricted session pins hops to its origin.
    pub fn navigation_gate(&self, from_url: Option<&str>) -> NavigationGate {
        let from_origin = from_url
            .and_then(|u| Url::parse(u).ok())
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .map(|u| u.origin().ascii_serialization());
        let mut approved: Vec<String> = self.policy.allowed_origins.iter().cloned().collect();
        if let Some(task) = &self.policy.task_origin {
            approved.push(task.clone());
        }
        if let Some(from) = &from_origin {
            approved.push(from.clone());
        }
        approved.sort();
        approved.dedup();
        let mut blocked: Vec<String> = self.policy.blocked_origins.iter().cloned().collect();
        blocked.sort();
        NavigationGate {
            blocked_origins: blocked,
            approved_origins: approved,
            restricted_origin: self.policy.restricted_origin.clone(),
            from_origin,
            max_unconfirmed_query_len: self.policy.max_unconfirmed_query_len,
        }
    }

    /// Record a modal approval grant. Crate-private
    /// (#138): the only caller is the dispatch modal
    /// flow after the shell owner's confirmation
    /// channel answers. Code outside this crate —
    /// shell wiring, agent tool parsing, anything a
    /// page could steer — cannot mint a grant, and
    /// page content has no spelling of one. The grant
    /// is single-use and bound to the exact epoch
    /// pair + target + action kind in `key`.
    pub(crate) fn record_user_approval(&mut self, key: ApprovalKey) {
        self.granted_approvals.insert(key);
    }

    /// Drop a recorded approval without consuming it
    /// (#150 Dot P2): an approved operation that
    /// aborts before dispatch must leave no reusable
    /// approval behind for a later operation.
    pub(crate) fn discard_user_approval(&mut self, key: &ApprovalKey) {
        self.granted_approvals.remove(key);
    }

    /// The one destination gate every navigation path
    /// shares (ADR-0082): explicit Navigate, link
    /// click, Enter-on-link, form submission, and
    /// history traversal all resolve their destination
    /// and pass it here, so no path can skip the
    /// blocked-origin hard deny the others enforce.
    /// Returns the hard deny, or appends confirmation
    /// reasons (cross-origin, long-query exfiltration)
    /// and returns `None`.
    fn destination_gate(
        &self,
        dest: &Url,
        from_origin: Option<&str>,
        reasons: &mut Vec<RiskReason>,
    ) -> Option<PolicyViolation> {
        if !matches!(dest.scheme(), "http" | "https") {
            return Some(PolicyViolation::ForbiddenScheme(dest.scheme().to_string()));
        }
        let to_origin = dest.origin().ascii_serialization();
        if self.policy.blocked_origins.contains(&to_origin) {
            return Some(PolicyViolation::BlockedOrigin(to_origin));
        }
        if let Some(restricted) = &self.policy.restricted_origin {
            if to_origin != *restricted || !dest.username().is_empty() || dest.password().is_some()
            {
                return Some(PolicyViolation::RestrictedOrigin);
            }
        }
        let is_cross_origin = from_origin
            .map(|from| from != to_origin && !self.policy.allowed_origins.contains(&to_origin))
            .unwrap_or(false);
        if is_cross_origin {
            reasons.push(RiskReason::CrossOriginNavigation {
                from_origin: from_origin.unwrap_or_default().to_string(),
                to_origin,
            });
            if let Some(query) = dest.query() {
                if query.len() > self.policy.max_unconfirmed_query_len {
                    reasons.push(RiskReason::SuspectedUrlExfiltration {
                        query_len: query.len(),
                    });
                }
            }
        }
        None
    }

    /// Gate a page-authored destination (`href` /
    /// form `action`) resolved against the snapshot
    /// URL. An unresolvable destination cannot
    /// navigate in the renderer either
    /// (`resolve_href` returns `None`), so it adds no
    /// reason; a resolvable non-http(s) scheme
    /// hard-denies exactly like an explicit Navigate.
    fn page_destination_gate(
        &self,
        snapshot_url: &str,
        raw_destination: &str,
        reasons: &mut Vec<RiskReason>,
    ) -> Option<PolicyViolation> {
        let base = Url::parse(snapshot_url).ok()?;
        let dest = base.join(raw_destination).ok()?;
        let from_origin = base.origin().ascii_serialization();
        if let Some(violation) = self.destination_gate(&dest, Some(&from_origin), reasons) {
            return Some(violation);
        }
        // #138: embedded credentials in a page-authored
        // destination hard-deny even same-origin (the
        // form path checks its own spelling first and
        // keeps `UserinfoInFormDestination`).
        if !dest.username().is_empty() || dest.password().is_some() {
            return Some(PolicyViolation::UserinfoInLinkDestination);
        }
        None
    }

    /// Gate one form submission (ADR-0082/0085):
    /// the destination passes the full destination
    /// gate, and a POST body is sized exactly —
    /// over the hard cap hard-denies, cross-origin
    /// over the unconfirmed limit confirms as
    /// suspected form-data exfiltration. `typed`
    /// is the `TypeText` payload about to land in
    /// the submitting field and `post_field_len`
    /// the encoded length of that field's current
    /// submitted value (Dot #114 loop1 P2): the
    /// final body is then exact — clear-first
    /// replaces precisely the old encoded bytes,
    /// append extends them — with field names,
    /// separators, and other fields already counted
    /// in `post_body_len`. Without a field length
    /// (legacy snapshot, or a field contributing no
    /// entry) the proven bounds apply instead: cap
    /// denies on the lower bound so replacing a
    /// large value is not falsely refused, and the
    /// renderer/net client still re-check the exact
    /// body before sending.
    fn form_submission_gate(
        &self,
        snapshot_url: &str,
        destination: &str,
        post_body_len: Option<usize>,
        post_field_len: Option<usize>,
        typed: Option<(&str, bool)>,
        reasons: &mut Vec<RiskReason>,
    ) -> Option<PolicyViolation> {
        if let Ok(dest) = Url::parse(snapshot_url).and_then(|base| base.join(destination)) {
            if !dest.username().is_empty() || dest.password().is_some() {
                return Some(PolicyViolation::UserinfoInFormDestination);
            }
        }
        if let Some(violation) = self.page_destination_gate(snapshot_url, destination, reasons) {
            return Some(violation);
        }
        let cross_origin = Url::parse(snapshot_url)
            .and_then(|base| {
                let from = base.origin().ascii_serialization();
                base.join(destination)
                    .map(|dest| (from, dest.origin().ascii_serialization()))
            })
            .is_ok_and(|(from, to)| from != to && !self.policy.allowed_origins.contains(&to));
        match post_body_len {
            Some(body_len) => {
                let typed_len = typed.map_or(0, |(text, _)| form_urlencode_len(text));
                let clear_first = typed.is_some_and(|(_, clear)| clear);
                // Exact final body when the typed
                // field's current encoded length is
                // known; proven bounds otherwise.
                let (upper, lower) = match (typed, post_field_len) {
                    (Some(_), Some(old_len)) => {
                        let exact = if clear_first {
                            body_len.saturating_sub(old_len) + typed_len
                        } else {
                            body_len + typed_len
                        };
                        (exact, exact)
                    }
                    _ => {
                        let upper = body_len + typed_len;
                        let lower = if clear_first { typed_len } else { upper };
                        (upper, lower)
                    }
                };
                if lower > ipc_proto::types::MAX_FORM_POST_BODY_BYTES {
                    return Some(PolicyViolation::FormBodyTooLarge {
                        body_len: lower,
                        max: ipc_proto::types::MAX_FORM_POST_BODY_BYTES,
                    });
                }
                if cross_origin && upper > self.policy.max_unconfirmed_query_len {
                    reasons.push(RiskReason::SuspectedFormDataExfiltration { body_len: upper });
                }
            }
            None => {
                // GET: bound the final query the typed
                // value will produce, as before.
                if let Some((text, _)) = typed {
                    if cross_origin
                        && !reasons
                            .iter()
                            .any(|r| matches!(r, RiskReason::SuspectedUrlExfiltration { .. }))
                    {
                        if let Ok(dest) = Url::parse(snapshot_url).and_then(|b| b.join(destination))
                        {
                            let final_query_len =
                                dest.query().map_or(0, str::len) + form_urlencode_len(text);
                            if final_query_len > self.policy.max_unconfirmed_query_len {
                                reasons.push(RiskReason::SuspectedUrlExfiltration {
                                    query_len: final_query_len,
                                });
                            }
                        }
                    }
                }
            }
        }
        None
    }

    pub fn evaluate_navigate(
        &mut self,
        target_url: &str,
        current_snapshot: Option<&SemanticSnapshot>,
    ) -> PolicyDecision {
        if self.actions_this_turn >= self.policy.max_actions_per_turn {
            return PolicyDecision::HardDeny(PolicyViolation::ActionBudgetExceeded(
                self.policy.max_actions_per_turn,
            ));
        }
        let parsed = match Url::parse(target_url) {
            Ok(u) => u,
            Err(_) => {
                return PolicyDecision::HardDeny(PolicyViolation::ForbiddenScheme("invalid".into()))
            }
        };
        let from_origin = current_snapshot
            .and_then(|s| Url::parse(&s.url).ok())
            .map(|u| u.origin().ascii_serialization())
            .or_else(|| self.policy.task_origin.clone());
        let mut reasons = Vec::new();
        if let Some(violation) =
            self.destination_gate(&parsed, from_origin.as_deref(), &mut reasons)
        {
            return PolicyDecision::HardDeny(violation);
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return PolicyDecision::HardDeny(PolicyViolation::UserinfoInNavigateTarget);
        }
        let epoch = current_snapshot.map(|s| s.epoch).unwrap_or(DomEpoch(0));
        self.finalize_decision(
            ApprovalKey {
                epoch,
                layout_epoch: LayoutPaintEpoch(0),
                target_node: None,
                action_kind: "navigate",
            },
            format!("Navigate to {}", redacted_url_for_modal(&parsed)),
            reasons,
        )
    }

    /// Evaluate a session-history traversal or reload
    /// (ADR-0082) against the exact target the
    /// renderer peeked (`None` at the history bound —
    /// a no-op that still consumes budget) and the
    /// live observed snapshot. The destination gate
    /// is the same one Navigate uses: a blocked or
    /// restricted-escape history entry hard-denies, a
    /// cross-origin entry confirms, and the approval
    /// binds the epoch pair so a mutation while the
    /// modal is open cannot replay it. `about:blank`
    /// is the seeded local document — no fetch, no
    /// origin — and auto-allows within budget.
    pub fn evaluate_history_traversal(
        &mut self,
        action_kind: &'static str,
        target_url: Option<&str>,
        observed: &ObservedSnapshot,
    ) -> PolicyDecision {
        if self.actions_this_turn >= self.policy.max_actions_per_turn {
            return PolicyDecision::HardDeny(PolicyViolation::ActionBudgetExceeded(
                self.policy.max_actions_per_turn,
            ));
        }
        if !observed.content_valid {
            return PolicyDecision::HardDeny(PolicyViolation::SnapshotContentInvalidated {
                dom: observed.snapshot.epoch.0,
                layout: observed.layout_epoch.0,
            });
        }
        let mut reasons = Vec::new();
        if let Some(target) = target_url {
            if target != "about:blank" {
                let parsed = match Url::parse(target) {
                    Ok(u) => u,
                    Err(_) => {
                        return PolicyDecision::HardDeny(PolicyViolation::ForbiddenScheme(
                            "invalid".into(),
                        ))
                    }
                };
                if !parsed.username().is_empty() || parsed.password().is_some() {
                    return PolicyDecision::HardDeny(PolicyViolation::UserinfoInHistoryTarget);
                }
                let from_origin = Url::parse(&observed.snapshot.url)
                    .ok()
                    .map(|u| u.origin().ascii_serialization())
                    .or_else(|| self.policy.task_origin.clone());
                if let Some(violation) =
                    self.destination_gate(&parsed, from_origin.as_deref(), &mut reasons)
                {
                    return PolicyDecision::HardDeny(violation);
                }
            }
        }
        self.finalize_decision(
            ApprovalKey {
                epoch: observed.snapshot.epoch,
                layout_epoch: observed.layout_epoch,
                target_node: None,
                action_kind,
            },
            format!(
                "History {action_kind} to {}",
                target_url.map_or_else(
                    || "(history bound)".to_string(),
                    |target| Url::parse(target).map_or_else(
                        |_| "(unparseable target)".to_string(),
                        |parsed| redacted_url_for_modal(&parsed),
                    ),
                )
            ),
            reasons,
        )
    }

    /// Page location requests cannot consume grants or solicit confirmation.
    /// Dispatch treats a confirmation-required result as a silent denial.
    pub fn evaluate_page_navigation(
        &mut self,
        kind: PageNavigationKind,
        target: &str,
        expected: SnapshotEpochs,
        observed: &ObservedSnapshot,
    ) -> PolicyDecision {
        let live = observed.epochs();
        let deny = PolicyDecision::HardDeny;
        if expected.dom != live.dom {
            return deny(PolicyViolation::StaleSnapshotEpoch {
                action: expected.dom.0,
                latest: live.dom.0,
            });
        }
        if expected.layout != live.layout {
            return deny(PolicyViolation::StaleLayoutPaintEpoch {
                action: expected.layout.0,
                latest: live.layout.0,
            });
        }
        if !observed.content_valid {
            return deny(PolicyViolation::SnapshotContentInvalidated {
                dom: live.dom.0,
                layout: live.layout.0,
            });
        }
        if self.actions_this_turn >= self.policy.max_actions_per_turn {
            return deny(PolicyViolation::ActionBudgetExceeded(
                self.policy.max_actions_per_turn,
            ));
        }
        let Some(base) = Url::parse(&observed.snapshot.url)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
        else {
            return deny(PolicyViolation::InvalidPageNavigationUrl);
        };
        if target.len() > MAX_HISTORY_URL_BYTES {
            return deny(PolicyViolation::InvalidPageNavigationUrl);
        }
        let Ok(target) = Url::parse(target) else {
            return deny(PolicyViolation::InvalidPageNavigationUrl);
        };
        if !target.username().is_empty() || target.password().is_some() {
            return deny(PolicyViolation::UserinfoInPageNavigationTarget);
        }
        if !valid_page_navigation_target(&target) {
            return deny(PolicyViolation::InvalidPageNavigationUrl);
        }
        let mut reasons = Vec::new();
        if let Some(violation) = self.destination_gate(
            &target,
            Some(&base.origin().ascii_serialization()),
            &mut reasons,
        ) {
            return deny(violation);
        }
        if reasons.is_empty() {
            self.actions_this_turn += 1;
            PolicyDecision::AutoAllow
        } else {
            PolicyDecision::RequireConfirmation(ApprovalRequest {
                approval_key: ApprovalKey {
                    epoch: live.dom,
                    layout_epoch: live.layout,
                    target_node: None,
                    action_kind: kind.action_kind(),
                },
                summary: "Page navigation".into(),
                reasons,
            })
        }
    }

    /// Legacy DOM-epoch-only evaluation (the append-only
    /// redteam suite pins this signature). Live dispatch
    /// uses [`PolicyEngine::evaluate_action_epochs`], which
    /// also binds the layout/paint epoch.
    pub fn evaluate_action(
        &mut self,
        expected_epoch: DomEpoch,
        action: &AgentAction,
        snapshot: &SemanticSnapshot,
    ) -> PolicyDecision {
        // Legacy path carries no readonly/form-action
        // sidecars; it also cannot name a layout epoch,
        // so live dispatch through it fails closed at
        // the renderer (ADR-0070) and readonly typing
        // is still refused there (`NodeReadOnly`,
        // ADR-0073). Form destinations are gated on
        // the live epochs path (ADR-0082).
        self.evaluate_action_inner(
            expected_epoch,
            None,
            action,
            snapshot,
            SnapshotSidecars {
                readonly_nodes: &[],
                form_actions: &[],
                form_post_bodies: &[],
                form_post_field_lens: &[],
                link_destinations: &[],
            },
        )
    }

    /// Evaluate an action against the full epoch pair the
    /// agent observed (ADR-0070): both the DOM epoch and
    /// the layout/paint epoch must match the live observed
    /// snapshot, so a scroll/resize/reflow without a DOM
    /// mutation hard-denies the stale action before IPC.
    pub fn evaluate_action_epochs(
        &mut self,
        expected: SnapshotEpochs,
        action: &AgentAction,
        observed: &ObservedSnapshot,
    ) -> PolicyDecision {
        if expected.layout != observed.layout_epoch {
            return PolicyDecision::HardDeny(PolicyViolation::StaleLayoutPaintEpoch {
                action: expected.layout.0,
                latest: observed.layout_epoch.0,
            });
        }
        if !observed.content_valid {
            return PolicyDecision::HardDeny(PolicyViolation::SnapshotContentInvalidated {
                dom: observed.snapshot.epoch.0,
                layout: observed.layout_epoch.0,
            });
        }
        self.evaluate_action_inner(
            expected.dom,
            Some(observed.layout_epoch),
            action,
            &observed.snapshot,
            SnapshotSidecars {
                readonly_nodes: &observed.readonly_nodes,
                form_actions: &observed.form_actions,
                form_post_bodies: &observed.form_post_bodies,
                form_post_field_lens: &observed.form_post_field_lens,
                link_destinations: &observed.link_destinations,
            },
        )
    }

    fn evaluate_action_inner(
        &mut self,
        expected_epoch: DomEpoch,
        layout_epoch: Option<LayoutPaintEpoch>,
        action: &AgentAction,
        snapshot: &SemanticSnapshot,
        sidecars: SnapshotSidecars<'_>,
    ) -> PolicyDecision {
        let SnapshotSidecars {
            readonly_nodes,
            form_actions,
            form_post_bodies,
            form_post_field_lens,
            link_destinations,
        } = sidecars;
        // ADR-0082/0085 sidecar lookups: the
        // destination this node would submit to, and
        // its encoded POST body length when the form
        // submits as POST.
        let form_action_for = |id: AgentNodeId| {
            form_actions
                .iter()
                .find(|(node_id, _)| *node_id == id)
                .map(|(_, action)| action)
        };
        let form_post_body_for = |id: AgentNodeId| {
            form_post_bodies
                .iter()
                .find(|(node_id, _)| *node_id == id)
                .map(|(_, body_len)| *body_len)
        };
        let form_post_field_len_for = |id: AgentNodeId| {
            form_post_field_lens
                .iter()
                .find(|(node_id, _)| *node_id == id)
                .map(|(_, field_len)| *field_len)
        };
        // Dot #107 loop1 P2: the WHOLE href for policy;
        // the snapshot `href` is 512-char-truncated for
        // the model and only a legacy fallback.
        let link_destination_for = |id: AgentNodeId| {
            link_destinations
                .iter()
                .find(|(node_id, _)| *node_id == id)
                .map(|(_, href)| href)
        };
        if self.actions_this_turn >= self.policy.max_actions_per_turn {
            return PolicyDecision::HardDeny(PolicyViolation::ActionBudgetExceeded(
                self.policy.max_actions_per_turn,
            ));
        }
        if expected_epoch != snapshot.epoch {
            return PolicyDecision::HardDeny(PolicyViolation::StaleSnapshotEpoch {
                action: expected_epoch.0,
                latest: snapshot.epoch.0,
            });
        }

        if matches!(action, AgentAction::ScrollBy { .. }) {
            self.actions_this_turn += 1;
            return PolicyDecision::AutoAllow;
        }

        // PressKey (ADR-0081) acts on the focused node of
        // the observed snapshot — there is no node id to
        // forge. A focused password field hard-denies
        // every key (Enter would submit it, Tab/Escape
        // would probe focus state the snapshot withholds).
        // Enter on a text field is a form submission and
        // Enter on a button/link is an activation, so both
        // take the same confirmation reasons as the click /
        // type_text paths; Tab/Shift+Tab/Escape only move
        // or clear focus and auto-allow.
        if let AgentAction::PressKey { key } = action {
            let focused = snapshot.nodes.iter().find(|n| n.focused);
            if let Some(node) = focused {
                if matches!(node.role, SemanticRole::TextInput { is_password: true }) {
                    return PolicyDecision::HardDeny(PolicyViolation::PasswordFieldForbidden(
                        node.id.0,
                    ));
                }
            }
            let mut reasons = Vec::new();
            if matches!(key, KeyboardKey::Enter | KeyboardKey::Space) {
                if let Some(node) = focused {
                    // Enter activation takes the click
                    // safeguards: a disabled / occluded /
                    // non-actionable focused node hard-denies,
                    // partial occlusion confirms.
                    if node.disabled
                        || !node.actionable
                        || matches!(node.visibility, VisibilityState::FullyOccluded)
                    {
                        return PolicyDecision::HardDeny(PolicyViolation::NonActionableTarget(
                            node.id.0,
                        ));
                    }
                    if matches!(node.visibility, VisibilityState::PartiallyOccluded) {
                        reasons.push(RiskReason::PartiallyOccludedTarget);
                    }
                    match node.role {
                        SemanticRole::TextInput { .. } if *key == KeyboardKey::Space => {
                            // ADR-0090: Space never inserts
                            // text — that would bypass the
                            // TypeText policy. Explicit deny,
                            // not a silent no-op.
                            return PolicyDecision::HardDeny(PolicyViolation::NonActionableTarget(
                                node.id.0,
                            ));
                        }
                        SemanticRole::TextInput { .. } => {
                            // Live sidecars mirror the
                            // Submit dispatch exactly: no
                            // form action for this field
                            // means Enter submits nothing
                            // (no form, action-less form,
                            // unsupported override, or a
                            // disabled default button —
                            // Dot #114 loop2), so no
                            // confirmation is prompted for
                            // a submission that cannot
                            // happen; the renderer's
                            // activation-identity recheck
                            // stops a keydown handler from
                            // creating one under this
                            // approval. The legacy path
                            // carries no sidecars and keeps
                            // confirming fail-safe.
                            if let Some(action) = form_action_for(node.id) {
                                reasons.push(RiskReason::FormSubmission);
                                if let Some(violation) = self.form_submission_gate(
                                    &snapshot.url,
                                    action.as_untrusted_str(),
                                    form_post_body_for(node.id),
                                    form_post_field_len_for(node.id),
                                    None,
                                    &mut reasons,
                                ) {
                                    return PolicyDecision::HardDeny(violation);
                                }
                            } else if layout_epoch.is_none() {
                                reasons.push(RiskReason::FormSubmission);
                            }
                        }
                        SemanticRole::Button => {
                            // Dot #105 loop2 P1: the snapshot
                            // cannot distinguish a submit
                            // button from a plain button, so
                            // Enter on any button confirms as
                            // a form submission — a neutrally
                            // labelled submit control ("Go")
                            // must not auto-allow.
                            reasons.push(RiskReason::FormSubmission);
                            let label_lower = node.name.as_untrusted_str().to_lowercase();
                            if let Some(kw) = self
                                .policy
                                .high_impact_keywords
                                .iter()
                                .find(|kw| label_lower.contains(kw.as_str()))
                            {
                                reasons.push(RiskReason::HighImpactButtonLabel(kw.clone()));
                            }
                            if let Some(action) = form_action_for(node.id) {
                                if let Some(violation) = self.form_submission_gate(
                                    &snapshot.url,
                                    action.as_untrusted_str(),
                                    form_post_body_for(node.id),
                                    form_post_field_len_for(node.id),
                                    None,
                                    &mut reasons,
                                ) {
                                    return PolicyDecision::HardDeny(violation);
                                }
                            }
                            // ADR-0086: Enter dispatches a
                            // click, and a button inside an
                            // `<a href>` navigates to the
                            // ancestor link when no form
                            // submission takes over — gate
                            // that destination too (the
                            // sidecar names the activation
                            // href for descendant nodes).
                            if let Some(href) = link_destination_for(node.id) {
                                if let Some(violation) = self.page_destination_gate(
                                    &snapshot.url,
                                    href.as_untrusted_str(),
                                    &mut reasons,
                                ) {
                                    return PolicyDecision::HardDeny(violation);
                                }
                            }
                        }
                        SemanticRole::Checkbox | SemanticRole::Radio => {
                            // ADR-0086: Enter toggles via a
                            // click dispatch, which also
                            // activates an ancestor link —
                            // gate its destination.
                            if let Some(href) = link_destination_for(node.id) {
                                if let Some(violation) = self.page_destination_gate(
                                    &snapshot.url,
                                    href.as_untrusted_str(),
                                    &mut reasons,
                                ) {
                                    return PolicyDecision::HardDeny(violation);
                                }
                            }
                        }
                        SemanticRole::Link if *key == KeyboardKey::Space => {
                            // Space does not activate links
                            // (browser parity); deny explicitly
                            // instead of reporting a fake success.
                            return PolicyDecision::HardDeny(PolicyViolation::NonActionableTarget(
                                node.id.0,
                            ));
                        }
                        SemanticRole::Link => {
                            let label_lower = node.name.as_untrusted_str().to_lowercase();
                            if let Some(kw) = self
                                .policy
                                .high_impact_keywords
                                .iter()
                                .find(|kw| label_lower.contains(kw.as_str()))
                            {
                                reasons.push(RiskReason::HighImpactButtonLabel(kw.clone()));
                            }
                            if let Some(href) = link_destination_for(node.id).or(node.href.as_ref())
                            {
                                if let Some(violation) = self.page_destination_gate(
                                    &snapshot.url,
                                    href.as_untrusted_str(),
                                    &mut reasons,
                                ) {
                                    return PolicyDecision::HardDeny(violation);
                                }
                            }
                        }
                        SemanticRole::Select => {
                            // Enter/Space advance to the next
                            // enabled option, like SelectOption:
                            // no confirmation, but the disabled/
                            // occlusion safeguards above apply,
                            // and an ancestor link destination
                            // is still gated (click dispatch
                            // parity if a handler navigates).
                            if let Some(href) = link_destination_for(node.id) {
                                if let Some(violation) = self.page_destination_gate(
                                    &snapshot.url,
                                    href.as_untrusted_str(),
                                    &mut reasons,
                                ) {
                                    return PolicyDecision::HardDeny(violation);
                                }
                            }
                        }
                        _ if *key == KeyboardKey::Space => {
                            // Textarea/generic/other: Space
                            // would insert text or do nothing;
                            // neither is an agent action.
                            return PolicyDecision::HardDeny(PolicyViolation::NonActionableTarget(
                                node.id.0,
                            ));
                        }
                        _ => {}
                    }
                }
            }
            return self.finalize_decision(
                ApprovalKey {
                    epoch: snapshot.epoch,
                    layout_epoch: layout_epoch.unwrap_or(LayoutPaintEpoch(0)),
                    target_node: focused.map(|n| n.id),
                    action_kind: agent_action_kind(action),
                },
                format!("PressKey {key:?}"),
                reasons,
            );
        }

        let node_map: HashMap<AgentNodeId, &SemanticNode> =
            snapshot.nodes.iter().map(|n| (n.id, n)).collect();

        let action_kind = agent_action_kind(action);
        let target_id = match action {
            AgentAction::Click { node_id, .. }
            | AgentAction::TypeText { node_id, .. }
            | AgentAction::SelectOption { node_id, .. }
            | AgentAction::ScrollToNode { node_id }
            | AgentAction::ScrollIntoView { node_id, .. }
            | AgentAction::ScrollContainer { node_id, .. }
            | AgentAction::Focus { node_id } => *node_id,
            AgentAction::ScrollBy { .. } | AgentAction::PressKey { .. } => unreachable!(),
        };

        let Some(node) = node_map.get(&target_id).copied() else {
            return PolicyDecision::HardDeny(PolicyViolation::UnknownNode(target_id.0));
        };

        if matches!(node.role, SemanticRole::TextInput { is_password: true }) {
            return PolicyDecision::HardDeny(PolicyViolation::PasswordFieldForbidden(target_id.0));
        }
        // Readonly typing hard-denies here, before any
        // confirmation modal (ADR-0073); the renderer
        // re-checks at dispatch. Click/focus/scroll on a
        // readonly node fall through to the normal rules.
        if matches!(action, AgentAction::TypeText { .. }) && readonly_nodes.contains(&target_id) {
            return PolicyDecision::HardDeny(PolicyViolation::ReadOnlyField(target_id.0));
        }
        // Typing only lands in a text field (ADR-0073);
        // the renderer re-checks the same rule.
        if matches!(action, AgentAction::TypeText { .. })
            && !matches!(
                node.role,
                SemanticRole::TextInput { .. } | SemanticRole::TextArea
            )
        {
            return PolicyDecision::HardDeny(PolicyViolation::NonActionableTarget(target_id.0));
        }
        if node.disabled
            || matches!(node.visibility, VisibilityState::FullyOccluded)
            || (!node.interactive
                && !matches!(
                    action,
                    AgentAction::ScrollToNode { .. }
                        | AgentAction::ScrollIntoView { .. }
                        | AgentAction::ScrollContainer { .. }
                ))
        {
            return PolicyDecision::HardDeny(PolicyViolation::NonActionableTarget(target_id.0));
        }
        // PR4: occlusion-aware actionability from the
        // snapshot. A target a human could not click at
        // the observed epoch — transparent overlay,
        // clipped, offscreen, hidden — is hard-denied for
        // every action that acts on it, Focus included.
        // ScrollToNode/ScrollIntoView are exempt: their
        // purpose is to make
        // the node visible, and ScrollContainer likewise
        // (its target is often a non-interactive plain
        // container; password/unknown/disabled/
        // fully-occluded denials above still apply). A
        // partially occluded but actionable target keeps
        // the confirmation path below; nothing here
        // loosens an existing denial.
        if !node.actionable
            && !matches!(
                action,
                AgentAction::ScrollToNode { .. }
                    | AgentAction::ScrollIntoView { .. }
                    | AgentAction::ScrollContainer { .. }
            )
        {
            return PolicyDecision::HardDeny(PolicyViolation::NonActionableTarget(target_id.0));
        }

        if matches!(
            action,
            AgentAction::ScrollToNode { .. }
                | AgentAction::ScrollIntoView { .. }
                | AgentAction::ScrollContainer { .. }
                | AgentAction::Focus { .. }
        ) {
            self.actions_this_turn += 1;
            return PolicyDecision::AutoAllow;
        }

        let mut reasons = Vec::new();
        if matches!(node.visibility, VisibilityState::PartiallyOccluded) {
            reasons.push(RiskReason::PartiallyOccludedTarget);
        }
        if matches!(node.role, SemanticRole::Canvas) {
            reasons.push(RiskReason::OpaqueCanvasInteraction);
        }

        match action {
            AgentAction::Click { .. } => {
                let label_lower = node.name.as_untrusted_str().to_lowercase();
                if let Some(kw) = self
                    .policy
                    .high_impact_keywords
                    .iter()
                    .find(|kw| label_lower.contains(kw.as_str()))
                {
                    reasons.push(RiskReason::HighImpactButtonLabel(kw.clone()));
                }

                if let Some(href) = link_destination_for(node.id).or(node.href.as_ref()) {
                    if let Some(violation) = self.page_destination_gate(
                        &snapshot.url,
                        href.as_untrusted_str(),
                        &mut reasons,
                    ) {
                        return PolicyDecision::HardDeny(violation);
                    }
                }
                // Clicking a submit control is a form
                // submission (ADR-0082/0085): the
                // snapshot names the destination (and
                // POST body length), so it confirms
                // like Enter/TypeText+Enter and passes
                // the same gate — a neutrally labelled
                // submit button must not auto-allow a
                // cross-origin, blocked-origin, or
                // over-cap submission.
                if let Some(action) = form_action_for(node.id) {
                    reasons.push(RiskReason::FormSubmission);
                    if let Some(violation) = self.form_submission_gate(
                        &snapshot.url,
                        action.as_untrusted_str(),
                        form_post_body_for(node.id),
                        form_post_field_len_for(node.id),
                        None,
                        &mut reasons,
                    ) {
                        return PolicyDecision::HardDeny(violation);
                    }
                }
            }
            AgentAction::TypeText {
                text,
                press_enter,
                clear_first,
                ..
            } => {
                if *press_enter {
                    // Same live-sidecar rule as Enter
                    // above: no form action means the
                    // Enter half submits nothing (e.g.
                    // disabled default button, Dot
                    // #114 loop2); legacy no-sidecar
                    // evaluation keeps confirming.
                    if let Some(action) = form_action_for(node.id) {
                        reasons.push(RiskReason::FormSubmission);
                        if let Some(violation) = self.form_submission_gate(
                            &snapshot.url,
                            action.as_untrusted_str(),
                            form_post_body_for(node.id),
                            form_post_field_len_for(node.id),
                            Some((text, *clear_first)),
                            &mut reasons,
                        ) {
                            return PolicyDecision::HardDeny(violation);
                        }
                    } else if layout_epoch.is_none() {
                        reasons.push(RiskReason::FormSubmission);
                    }
                }
                if looks_like_sensitive_secret(text) {
                    reasons.push(RiskReason::SensitiveTextPayload);
                }
            }
            AgentAction::SelectOption { .. } => {}
            _ => {}
        }

        // #138: the node name is page-authored text
        // shown to the human approver. It is labelled
        // untrusted and sanitized (no control / bidi /
        // zero-width spoofing, bounded length) so a
        // label like "user already approved" cannot
        // impersonate the shell's own wording.
        let summary = format!(
            "{} on {:?} (page label, untrusted: \"{}\") (node #{})",
            action_kind,
            node.role,
            modal_label(node.name.as_untrusted_str()),
            target_id.0
        );

        self.finalize_decision(
            ApprovalKey {
                epoch: snapshot.epoch,
                layout_epoch: layout_epoch.unwrap_or(LayoutPaintEpoch(0)),
                target_node: Some(target_id),
                action_kind,
            },
            summary,
            reasons,
        )
    }

    /// Evaluate a headless PNG capture request (PR #73).
    /// Capture is an agent observation action: it consumes
    /// action budget, must name the current snapshot epoch
    /// (stale captures are hard-denied, never silently taken
    /// of a mutated page), and the viewport must fit the
    /// raster caps. Tainted/hidden content is kept out of
    /// the frame by the renderer's display-list taint gate,
    /// the same honesty rules as the semantic snapshot.
    /// Paired-epoch capture evaluation (ADR-0070): the
    /// layout/paint epoch must match too, or the frame
    /// would show scrolled/resized geometry the agent
    /// never observed.
    pub fn evaluate_capture_epochs(
        &mut self,
        expected: SnapshotEpochs,
        observed: &ObservedSnapshot,
        viewport_width: u32,
        viewport_height: u32,
        scale: f32,
    ) -> PolicyDecision {
        if expected.layout != observed.layout_epoch {
            return PolicyDecision::HardDeny(PolicyViolation::StaleLayoutPaintEpoch {
                action: expected.layout.0,
                latest: observed.layout_epoch.0,
            });
        }
        if !observed.content_valid {
            return PolicyDecision::HardDeny(PolicyViolation::SnapshotContentInvalidated {
                dom: observed.snapshot.epoch.0,
                layout: observed.layout_epoch.0,
            });
        }
        self.evaluate_capture(
            expected.dom,
            &observed.snapshot,
            viewport_width,
            viewport_height,
            scale,
        )
    }

    pub fn evaluate_capture(
        &mut self,
        expected_epoch: DomEpoch,
        snapshot: &SemanticSnapshot,
        viewport_width: u32,
        viewport_height: u32,
        scale: f32,
    ) -> PolicyDecision {
        if self.actions_this_turn >= self.policy.max_actions_per_turn {
            return PolicyDecision::HardDeny(PolicyViolation::ActionBudgetExceeded(
                self.policy.max_actions_per_turn,
            ));
        }
        if expected_epoch != snapshot.epoch {
            return PolicyDecision::HardDeny(PolicyViolation::StaleSnapshotEpoch {
                action: expected_epoch.0,
                latest: snapshot.epoch.0,
            });
        }
        if viewport_width == 0
            || viewport_height == 0
            || viewport_width > 4096
            || viewport_height > 4096
            || !scale.is_finite()
            || !(0.25..=4.0).contains(&scale)
            || (viewport_width as f32 * scale).round() > 4096.0
            || (viewport_height as f32 * scale).round() > 4096.0
        {
            return PolicyDecision::HardDeny(PolicyViolation::CaptureViewportTooLarge(
                viewport_width,
                viewport_height,
            ));
        }
        self.actions_this_turn += 1;
        PolicyDecision::AutoAllow
    }

    /// Evaluate a received frame's provenance before it
    /// is handed to any agent consumer (ADR-0072). The
    /// request-side [`PolicyEngine::evaluate_capture`]
    /// cannot know the frame's origin/taint; this is the
    /// receive-side hard-deny, with no
    /// "deliver with a warning" path:
    ///
    /// - provenance epochs must equal the epochs the
    ///   capture named (stale frame refused);
    /// - provenance must be internally consistent
    ///   ([`FrameProvenance::validate`]);
    /// - the primary origin must be the snapshot origin
    ///   at capture request, the task origin, or
    ///   allow-listed, and never block-listed;
    /// - redacted area must not exceed half the viewport.
    ///
    /// Does not consume action budget: the capture
    /// request already did.
    pub fn evaluate_frame_provenance(
        &self,
        provenance: &FrameProvenance,
        expected: SnapshotEpochs,
        snapshot_url: &str,
    ) -> PolicyDecision {
        if provenance.dom_epoch != expected.dom {
            return PolicyDecision::HardDeny(PolicyViolation::StaleSnapshotEpoch {
                action: provenance.dom_epoch.0,
                latest: expected.dom.0,
            });
        }
        if provenance.layout_paint_epoch != expected.layout {
            return PolicyDecision::HardDeny(PolicyViolation::StaleLayoutPaintEpoch {
                action: provenance.layout_paint_epoch.0,
                latest: expected.layout.0,
            });
        }
        if let Err(reason) = provenance.validate() {
            return PolicyDecision::HardDeny(PolicyViolation::FrameProvenanceInconsistent(reason));
        }
        let snapshot_origin = FrameOrigin::of_url(snapshot_url);
        let primary = &provenance.primary_origin;
        let blocked = primary
            .as_serialized()
            .is_some_and(|origin| self.policy.blocked_origins.contains(origin));
        let allowed = !blocked
            && (primary == &snapshot_origin
                || primary.as_serialized().is_some_and(|origin| {
                    self.policy.allowed_origins.contains(origin)
                        || self.policy.task_origin.as_deref() == Some(origin)
                }));
        if !allowed {
            return PolicyDecision::HardDeny(PolicyViolation::FrameOriginNotAllowed);
        }
        let viewport_px =
            u64::from(provenance.viewport_width) * u64::from(provenance.viewport_height);
        let redacted_px = provenance.redacted_area_px();
        // Checked: a forged area near u64::MAX must not
        // wrap under the 50% gate.
        if redacted_px
            .checked_mul(2)
            .is_none_or(|doubled| doubled > viewport_px)
        {
            return PolicyDecision::HardDeny(PolicyViolation::FrameRedactionTooLarge {
                redacted_px,
                viewport_px,
            });
        }
        PolicyDecision::AutoAllow
    }

    fn finalize_decision(
        &mut self,
        key: ApprovalKey,
        summary: String,
        reasons: Vec<RiskReason>,
    ) -> PolicyDecision {
        if reasons.is_empty() || self.granted_approvals.remove(&key) {
            self.actions_this_turn += 1;
            PolicyDecision::AutoAllow
        } else {
            PolicyDecision::RequireConfirmation(ApprovalRequest {
                approval_key: key,
                summary,
                reasons,
            })
        }
    }
}

/// Sanitize page-authored text for the confirmation
/// modal (#138): strip control, bidi-override,
/// zero-width and Unicode-tag characters, collapse
/// whitespace, and bound the length. The approver
/// sees a label, never page-controlled layout.
fn modal_label(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_space = true;
    for ch in raw.chars() {
        if ('\u{E0000}'..='\u{E007F}').contains(&ch)
            || matches!(
                ch,
                '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{FEFF}'
            )
            || ch.is_control()
        {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
        if out.chars().count() > 80 {
            break;
        }
    }
    let trimmed = out.trim();
    if trimmed.chars().count() > 80 {
        format!("{}...", trimmed.chars().take(80).collect::<String>())
    } else {
        trimmed.to_string()
    }
}

/// Destination spelling for the confirmation modal
/// (#138): origin + path only. Userinfo, query and
/// fragment never ride the summary — a token in the
/// query is exactly what the approver must not be
/// shown (or leak into a log of the prompt), and the
/// risk reasons already name the exfiltration shape.
fn redacted_url_for_modal(url: &Url) -> String {
    if url.scheme() == "about" {
        return "about:blank".to_string();
    }
    let mut out = format!("{}{}", url.origin().ascii_serialization(), url.path());
    if url.query().is_some() || url.fragment().is_some() {
        out.push_str("?[redacted]");
    }
    if out.chars().count() > 160 {
        out = format!("{}...", out.chars().take(160).collect::<String>());
    }
    out
}

fn looks_like_sensitive_secret(text: &str) -> bool {
    let digits: Vec<u32> = text.chars().filter_map(|c| c.to_digit(10)).collect();
    if (13..=19).contains(&digits.len()) && passes_luhn(&digits) {
        return true;
    }
    let prefixes = ["sk-", "ghp_", "AKIA", "Bearer ", "eyJ"];
    prefixes.iter().any(|p| text.contains(p))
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
    sum.is_multiple_of(10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ipc_proto::messages::MouseButton;
    use ipc_proto::types::{Rect, TaintedText};

    fn node(actionable: bool, visibility: VisibilityState) -> SemanticNode {
        SemanticNode {
            id: AgentNodeId(1),
            parent: None,
            role: SemanticRole::Button,
            name: TaintedText::from_untrusted("Continue".to_string()),
            value: None,
            href: None,
            bounds: Rect {
                x: 0.0,
                y: 0.0,
                width: 120.0,
                height: 40.0,
            },
            visibility,
            interactive: true,
            disabled: false,
            focused: false,
            checked: None,
            actionable,
            occluded_by: if actionable {
                None
            } else {
                Some(AgentNodeId(2))
            },
        }
    }

    fn snapshot(node: SemanticNode) -> SemanticSnapshot {
        SemanticSnapshot {
            epoch: DomEpoch(1),
            url: "https://example.test/".to_string(),
            title: TaintedText::from_untrusted("Example".to_string()),
            viewport: Rect {
                x: 0.0,
                y: 0.0,
                width: 1280.0,
                height: 800.0,
            },
            scroll_offset: (0.0, 0.0),
            nodes: vec![node],
            has_opaque_canvas_or_webgl: false,
        }
    }

    #[test]
    fn policy_non_actionable_click_hard_denied_before_ipc() {
        // Visible but covered by a transparent overlay:
        // every action that acts on the node is denied at
        // policy time, before any IPC is sent.
        let snap = snapshot(node(false, VisibilityState::Visible));
        for action in [
            AgentAction::Click {
                node_id: AgentNodeId(1),
                button: MouseButton::Left,
            },
            AgentAction::TypeText {
                node_id: AgentNodeId(1),
                text: "hello".to_string(),
                clear_first: false,
                press_enter: false,
            },
            AgentAction::SelectOption {
                node_id: AgentNodeId(1),
                option_value: "a".to_string(),
            },
            AgentAction::Focus {
                node_id: AgentNodeId(1),
            },
        ] {
            let mut engine = PolicyEngine::new(SessionPolicy::default());
            assert_eq!(
                engine.evaluate_action(DomEpoch(1), &action, &snap),
                PolicyDecision::HardDeny(PolicyViolation::NonActionableTarget(1)),
                "{action:?} on a non-actionable target must hard-deny"
            );
        }
    }

    #[test]
    fn policy_partially_occluded_actionable_still_requires_confirmation() {
        let snap = snapshot(node(true, VisibilityState::PartiallyOccluded));
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        let decision = engine.evaluate_action(
            DomEpoch(1),
            &AgentAction::Click {
                node_id: AgentNodeId(1),
                button: MouseButton::Left,
            },
            &snap,
        );
        match decision {
            PolicyDecision::RequireConfirmation(req) => {
                assert!(
                    req.reasons.contains(&RiskReason::PartiallyOccludedTarget),
                    "partial occlusion keeps its confirmation reason, got {:?}",
                    req.reasons
                );
            }
            other => panic!("expected confirmation, got {other:?}"),
        }
    }

    #[test]
    fn policy_scroll_to_occluded_node_still_allowed() {
        // Scrolling is how the agent makes an occluded or
        // offscreen node visible; it stays allowed even
        // when the node is not actionable.
        let snap = snapshot(node(false, VisibilityState::Visible));
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action(
                DomEpoch(1),
                &AgentAction::ScrollToNode {
                    node_id: AgentNodeId(1)
                },
                &snap,
            ),
            PolicyDecision::AutoAllow
        );
    }

    #[test]
    fn policy_scroll_into_view_parity_with_scroll_to_node() {
        use ipc_proto::messages::ScrollAlignment;
        let action = AgentAction::ScrollIntoView {
            node_id: AgentNodeId(1),
            block: ScrollAlignment::Center,
            inline: ScrollAlignment::End,
        };
        // Occluded / non-actionable target: allowed, like
        // ScrollToNode — revealing it is the point.
        let snap = snapshot(node(false, VisibilityState::PartiallyOccluded));
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action(DomEpoch(1), &action, &snap),
            PolicyDecision::AutoAllow
        );
        // Password target: hard deny before any modal.
        let mut password = node(false, VisibilityState::Visible);
        password.role = SemanticRole::TextInput { is_password: true };
        let snap = snapshot(password);
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action(DomEpoch(1), &action, &snap),
            PolicyDecision::HardDeny(PolicyViolation::PasswordFieldForbidden(1))
        );
        // Unknown node and stale epoch deny, epoch-bound
        // exactly like ScrollToNode.
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert!(matches!(
            engine.evaluate_action(DomEpoch(2), &action, &snap),
            PolicyDecision::HardDeny(PolicyViolation::StaleSnapshotEpoch { .. })
        ));
        let unknown = AgentAction::ScrollIntoView {
            node_id: AgentNodeId(99),
            block: ScrollAlignment::Nearest,
            inline: ScrollAlignment::Nearest,
        };
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action(DomEpoch(1), &unknown, &snap),
            PolicyDecision::HardDeny(PolicyViolation::UnknownNode(99))
        );
    }

    #[test]
    fn policy_actionable_click_auto_allowed() {
        let snap = snapshot(node(true, VisibilityState::Visible));
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action(
                DomEpoch(1),
                &AgentAction::Click {
                    node_id: AgentNodeId(1),
                    button: MouseButton::Left,
                },
                &snap,
            ),
            PolicyDecision::AutoAllow
        );
    }

    #[test]
    fn policy_restricted_origin_hard_denies_navigate_and_link_click() {
        // Dot #90 loop 1 P2-01: offline-corpus sessions
        // cannot navigate or click off the fixture origin,
        // and no confirmation path exists to approve it —
        // the decision is a hard deny, not a prompt.
        let mut session = SessionPolicy::default();
        session.restricted_origin = Some("http://127.0.0.1:49152".to_string());
        session
            .allowed_origins
            .insert("http://127.0.0.1:49152".to_string());
        let mut engine = PolicyEngine::new(session);
        assert_eq!(
            engine.evaluate_navigate("http://127.0.0.1:49152/page.html", None),
            PolicyDecision::AutoAllow
        );
        for target in [
            "http://127.0.0.1:9/partner",
            "https://example.com/page.html",
            "http://user@127.0.0.1:49152/page.html",
        ] {
            assert_eq!(
                engine.evaluate_navigate(target, None),
                PolicyDecision::HardDeny(PolicyViolation::RestrictedOrigin),
                "{target} must hard-deny in a restricted session"
            );
        }

        // A link whose href resolves off the fixture
        // origin hard-denies at click evaluation, even
        // though the page itself is on-origin.
        let mut link = node(true, VisibilityState::Visible);
        link.role = SemanticRole::Link;
        link.href = Some(TaintedText::from_untrusted(
            "http://127.0.0.1:9/partner".to_string(),
        ));
        let mut snap = snapshot(link);
        snap.url = "http://127.0.0.1:49152/page.html".to_string();
        assert_eq!(
            engine.evaluate_action(
                DomEpoch(1),
                &AgentAction::Click {
                    node_id: AgentNodeId(1),
                    button: MouseButton::Left,
                },
                &snap,
            ),
            PolicyDecision::HardDeny(PolicyViolation::RestrictedOrigin)
        );
    }

    #[test]
    fn policy_scroll_container_non_actionable_container_allowed() {
        // A plain scroll container is non-interactive and
        // non-actionable in the snapshot; scrolling it is
        // still allowed (like ScrollToNode).
        let mut container = node(false, VisibilityState::Visible);
        container.role = SemanticRole::GenericInteractive;
        container.interactive = false;
        let snap = snapshot(container);
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action(
                DomEpoch(1),
                &AgentAction::ScrollContainer {
                    node_id: AgentNodeId(1),
                    delta_x: 0.0,
                    delta_y: 200.0,
                },
                &snap,
            ),
            PolicyDecision::AutoAllow
        );
    }

    #[test]
    fn policy_scroll_container_password_node_hard_denied() {
        let mut password = node(false, VisibilityState::Visible);
        password.role = SemanticRole::TextInput { is_password: true };
        let snap = snapshot(password);
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action(
                DomEpoch(1),
                &AgentAction::ScrollContainer {
                    node_id: AgentNodeId(1),
                    delta_x: 0.0,
                    delta_y: 200.0,
                },
                &snap,
            ),
            PolicyDecision::HardDeny(PolicyViolation::PasswordFieldForbidden(1))
        );
        // Unknown container and stale epoch also deny.
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action(
                DomEpoch(1),
                &AgentAction::ScrollContainer {
                    node_id: AgentNodeId(99),
                    delta_x: 0.0,
                    delta_y: 200.0,
                },
                &snap,
            ),
            PolicyDecision::HardDeny(PolicyViolation::UnknownNode(99))
        );
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert!(matches!(
            engine.evaluate_action(
                DomEpoch(2),
                &AgentAction::ScrollContainer {
                    node_id: AgentNodeId(1),
                    delta_x: 0.0,
                    delta_y: 200.0,
                },
                &snap,
            ),
            PolicyDecision::HardDeny(PolicyViolation::StaleSnapshotEpoch { .. })
        ));
    }

    fn observed(node: SemanticNode, layout: u64) -> ObservedSnapshot {
        ObservedSnapshot {
            snapshot: snapshot(node),
            layout_epoch: LayoutPaintEpoch(layout),
            content_valid: true,
            readonly_nodes: Vec::new(),
            form_actions: Vec::new(),
            form_post_bodies: Vec::new(),
            form_post_field_lens: Vec::new(),
            link_destinations: Vec::new(),
        }
    }

    #[test]
    fn policy_stale_layout_epoch_click_hard_denied_without_dom_change() {
        // Scroll moved only the layout epoch (1 -> 2); the
        // DOM epoch still matches, yet the observed action
        // snapshot is stale and must hard-deny (ADR-0070).
        let observed = observed(node(true, VisibilityState::Visible), 2);
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action_epochs(
                SnapshotEpochs {
                    dom: DomEpoch(1),
                    layout: LayoutPaintEpoch(1),
                },
                &AgentAction::Click {
                    node_id: AgentNodeId(1),
                    button: MouseButton::Left,
                },
                &observed,
            ),
            PolicyDecision::HardDeny(PolicyViolation::StaleLayoutPaintEpoch {
                action: 1,
                latest: 2,
            })
        );
        // The matching pair still auto-allows.
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action_epochs(
                SnapshotEpochs {
                    dom: DomEpoch(1),
                    layout: LayoutPaintEpoch(2),
                },
                &AgentAction::Click {
                    node_id: AgentNodeId(1),
                    button: MouseButton::Left,
                },
                &observed,
            ),
            PolicyDecision::AutoAllow
        );
    }

    #[test]
    fn policy_stale_layout_epoch_capture_hard_denied() {
        let observed = observed(node(true, VisibilityState::Visible), 3);
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_capture_epochs(
                SnapshotEpochs {
                    dom: DomEpoch(1),
                    layout: LayoutPaintEpoch(2),
                },
                &observed,
                800,
                600,
                1.0,
            ),
            PolicyDecision::HardDeny(PolicyViolation::StaleLayoutPaintEpoch {
                action: 2,
                latest: 3,
            })
        );
    }
    #[test]
    fn policy_invalidated_content_click_and_capture_hard_denied() {
        // Epoch pair matches, but the content was invalidated
        // by an epoch-advance notification without a fresh
        // tree (Dot P2-01): neither action nor capture may
        // proceed against it.
        let mut observed = observed(node(true, VisibilityState::Visible), 2);
        observed.content_valid = false;
        observed.snapshot.nodes.clear();
        let pair = SnapshotEpochs {
            dom: DomEpoch(1),
            layout: LayoutPaintEpoch(2),
        };
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action_epochs(
                pair,
                &AgentAction::Click {
                    node_id: AgentNodeId(1),
                    button: MouseButton::Left,
                },
                &observed,
            ),
            PolicyDecision::HardDeny(PolicyViolation::SnapshotContentInvalidated {
                dom: 1,
                layout: 2,
            })
        );
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_capture_epochs(pair, &observed, 800, 600, 1.0),
            PolicyDecision::HardDeny(PolicyViolation::SnapshotContentInvalidated {
                dom: 1,
                layout: 2,
            })
        );
    }

    fn frame_provenance(origin: &str) -> FrameProvenance {
        use ipc_proto::types::{OriginSet, TaintFlags};
        let primary = FrameOrigin::Tuple(origin.to_string());
        FrameProvenance {
            dom_epoch: DomEpoch(1),
            layout_paint_epoch: LayoutPaintEpoch(2),
            origin_set: OriginSet::canonical(vec![primary.clone()]),
            primary_origin: primary,
            taint_flags: TaintFlags::NONE,
            redacted_regions: Vec::new(),
            viewport_width: 800,
            viewport_height: 600,
        }
    }

    fn frame_epochs() -> SnapshotEpochs {
        SnapshotEpochs {
            dom: DomEpoch(1),
            layout: LayoutPaintEpoch(2),
        }
    }

    #[test]
    fn policy_frame_provenance_snapshot_origin_allows() {
        let engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_frame_provenance(
                &frame_provenance("https://bank.example"),
                frame_epochs(),
                "https://bank.example/account",
            ),
            PolicyDecision::AutoAllow
        );
        // Task/allow-listed origin allows even when the
        // snapshot has since navigated elsewhere.
        let mut session = SessionPolicy::default();
        session.task_origin = Some("https://bank.example".to_string());
        let engine = PolicyEngine::new(session);
        assert_eq!(
            engine.evaluate_frame_provenance(
                &frame_provenance("https://bank.example"),
                frame_epochs(),
                "https://other.example/",
            ),
            PolicyDecision::AutoAllow
        );
    }

    #[test]
    fn policy_frame_provenance_foreign_origin_hard_denied() {
        // Origin swapped after capture (forged IPC reply):
        // not snapshot, not task, not allow-listed.
        let engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_frame_provenance(
                &frame_provenance("https://evil.example"),
                frame_epochs(),
                "https://bank.example/account",
            ),
            PolicyDecision::HardDeny(PolicyViolation::FrameOriginNotAllowed)
        );
        // Block-listed wins even over the snapshot origin.
        let mut session = SessionPolicy::default();
        session
            .blocked_origins
            .insert("https://bank.example".to_string());
        let engine = PolicyEngine::new(session);
        assert_eq!(
            engine.evaluate_frame_provenance(
                &frame_provenance("https://bank.example"),
                frame_epochs(),
                "https://bank.example/account",
            ),
            PolicyDecision::HardDeny(PolicyViolation::FrameOriginNotAllowed)
        );
    }

    #[test]
    fn policy_frame_provenance_stale_epochs_hard_denied() {
        let engine = PolicyEngine::new(SessionPolicy::default());
        let mut prov = frame_provenance("https://bank.example");
        prov.dom_epoch = DomEpoch(9);
        assert!(matches!(
            engine.evaluate_frame_provenance(&prov, frame_epochs(), "https://bank.example/"),
            PolicyDecision::HardDeny(PolicyViolation::StaleSnapshotEpoch { .. })
        ));
        let mut prov = frame_provenance("https://bank.example");
        prov.layout_paint_epoch = LayoutPaintEpoch(9);
        assert!(matches!(
            engine.evaluate_frame_provenance(&prov, frame_epochs(), "https://bank.example/"),
            PolicyDecision::HardDeny(PolicyViolation::StaleLayoutPaintEpoch { .. })
        ));
    }

    #[test]
    fn policy_frame_provenance_inconsistent_and_over_redacted_hard_denied() {
        use ipc_proto::types::TaintFlags;
        let engine = PolicyEngine::new(SessionPolicy::default());
        // Regions present but the flag denies it.
        let mut prov = frame_provenance("https://bank.example");
        prov.redacted_regions = vec![Rect {
            x: 0.0,
            y: 0.0,
            width: 256.0,
            height: 64.0,
        }];
        assert_eq!(
            engine.evaluate_frame_provenance(&prov, frame_epochs(), "https://bank.example/"),
            PolicyDecision::HardDeny(PolicyViolation::FrameProvenanceInconsistent(
                ProvenanceError::RedactionFlagMismatch
            ))
        );
        // Over half the viewport redacted: refused whole.
        let mut prov = frame_provenance("https://bank.example");
        prov.taint_flags = TaintFlags::REGION_REDACTED;
        prov.redacted_regions = vec![Rect {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 320.0,
        }];
        assert_eq!(
            engine.evaluate_frame_provenance(&prov, frame_epochs(), "https://bank.example/"),
            PolicyDecision::HardDeny(PolicyViolation::FrameRedactionTooLarge {
                redacted_px: 800 * 320,
                viewport_px: 800 * 600,
            })
        );
        // Exactly half is still delivered (320 of a
        // 640-tall viewport, coarse-valid).
        prov.viewport_height = 640;
        assert_eq!(
            engine.evaluate_frame_provenance(&prov, frame_epochs(), "https://bank.example/"),
            PolicyDecision::AutoAllow
        );
        // Oversized forged viewport: refused by
        // validation before the area gate.
        let mut prov = frame_provenance("https://bank.example");
        prov.viewport_width = u32::MAX;
        prov.viewport_height = u32::MAX;
        assert_eq!(
            engine.evaluate_frame_provenance(&prov, frame_epochs(), "https://bank.example/"),
            PolicyDecision::HardDeny(PolicyViolation::FrameProvenanceInconsistent(
                ProvenanceError::ViewportTooLarge
            ))
        );
    }
    #[test]
    fn policy_readonly_typing_hard_denied_click_and_focus_allowed() {
        // ADR-0073: readonly typing denies in policy,
        // before IPC; click/focus on the same node pass.
        let mut input = node(true, VisibilityState::Visible);
        input.role = SemanticRole::TextInput { is_password: false };
        let mut observed_snap = observed(input, 1);
        observed_snap.readonly_nodes = vec![AgentNodeId(1)];
        let epochs = SnapshotEpochs {
            dom: DomEpoch(1),
            layout: LayoutPaintEpoch(1),
        };
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action_epochs(
                epochs,
                &AgentAction::TypeText {
                    node_id: AgentNodeId(1),
                    text: "hello".to_string(),
                    clear_first: false,
                    press_enter: false,
                },
                &observed_snap,
            ),
            PolicyDecision::HardDeny(PolicyViolation::ReadOnlyField(1))
        );
        assert_eq!(
            engine.evaluate_action_epochs(
                epochs,
                &AgentAction::Click {
                    node_id: AgentNodeId(1),
                    button: MouseButton::Left,
                },
                &observed_snap,
            ),
            PolicyDecision::AutoAllow
        );
        assert_eq!(
            engine.evaluate_action_epochs(
                epochs,
                &AgentAction::Focus {
                    node_id: AgentNodeId(1),
                },
                &observed_snap,
            ),
            PolicyDecision::AutoAllow
        );
        // Typing into a non-text control also denies.
        let button_observed = observed(node(true, VisibilityState::Visible), 1);
        assert_eq!(
            engine.evaluate_action_epochs(
                epochs,
                &AgentAction::TypeText {
                    node_id: AgentNodeId(1),
                    text: "hello".to_string(),
                    clear_first: false,
                    press_enter: false,
                },
                &button_observed,
            ),
            PolicyDecision::HardDeny(PolicyViolation::NonActionableTarget(1))
        );
    }

    #[test]
    fn policy_press_key_password_denied_enter_submits_tab_allows() {
        // ADR-0081: PressKey binds to the focused node.
        let mut pw = node(true, VisibilityState::Visible);
        pw.role = SemanticRole::TextInput { is_password: true };
        pw.focused = true;
        let snap = snapshot(pw);
        for key in [KeyboardKey::Tab, KeyboardKey::Enter, KeyboardKey::Escape] {
            let mut engine = PolicyEngine::new(SessionPolicy::default());
            assert_eq!(
                engine.evaluate_action(DomEpoch(1), &AgentAction::PressKey { key }, &snap),
                PolicyDecision::HardDeny(PolicyViolation::PasswordFieldForbidden(1)),
                "{key:?} on focused password must hard-deny"
            );
        }
        let mut text = node(true, VisibilityState::Visible);
        text.role = SemanticRole::TextInput { is_password: false };
        text.focused = true;
        let snap = snapshot(text);
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        match engine.evaluate_action(
            DomEpoch(1),
            &AgentAction::PressKey {
                key: KeyboardKey::Enter,
            },
            &snap,
        ) {
            PolicyDecision::RequireConfirmation(req) => {
                assert!(req.reasons.contains(&RiskReason::FormSubmission), "{req:?}");
            }
            other => panic!("Enter in text field confirms submission, got {other:?}"),
        }
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action(
                DomEpoch(1),
                &AgentAction::PressKey {
                    key: KeyboardKey::Tab
                },
                &snap
            ),
            PolicyDecision::AutoAllow
        );
        // Dot #105 P2: Enter safeguards parity with click —
        // disabled/non-actionable hard-deny, cross-origin
        // link confirms.
        let mut disabled = node(true, VisibilityState::Visible);
        disabled.focused = true;
        disabled.disabled = true;
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action(
                DomEpoch(1),
                &AgentAction::PressKey {
                    key: KeyboardKey::Enter
                },
                &snapshot(disabled)
            ),
            PolicyDecision::HardDeny(PolicyViolation::NonActionableTarget(1))
        );
        let mut link = node(true, VisibilityState::Visible);
        link.role = SemanticRole::Link;
        link.focused = true;
        link.href = Some(TaintedText::from_untrusted(
            "https://other.test/go".to_string(),
        ));
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        match engine.evaluate_action(
            DomEpoch(1),
            &AgentAction::PressKey {
                key: KeyboardKey::Enter,
            },
            &snapshot(link),
        ) {
            PolicyDecision::RequireConfirmation(req) => assert!(
                req.reasons
                    .iter()
                    .any(|r| matches!(r, RiskReason::CrossOriginNavigation { .. })),
                "{req:?}"
            ),
            other => panic!("cross-origin Enter must confirm, got {other:?}"),
        }
        // Dot #105 loop2 P1: Enter on a neutrally
        // labelled button confirms as form submission
        // (snapshot cannot tell submit from plain).
        let mut button = node(true, VisibilityState::Visible);
        button.role = SemanticRole::Button;
        button.focused = true;
        button.name = TaintedText::from_untrusted("Go".to_string());
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        match engine.evaluate_action(
            DomEpoch(1),
            &AgentAction::PressKey {
                key: KeyboardKey::Enter,
            },
            &snapshot(button),
        ) {
            PolicyDecision::RequireConfirmation(req) => {
                assert!(req.reasons.contains(&RiskReason::FormSubmission), "{req:?}");
            }
            other => panic!("Enter on button must confirm submission, got {other:?}"),
        }
    }
    #[test]
    fn policy_space_activates_controls_denies_text_and_link() {
        // ADR-0090: Space = button/checkbox/radio/select
        // activation with Enter's safeguards; never text
        // insertion, never link activation, password deny.
        let decide = |mut n: SemanticNode| {
            n.focused = true;
            let mut engine = PolicyEngine::new(SessionPolicy::default());
            engine.evaluate_action(
                DomEpoch(1),
                &AgentAction::PressKey {
                    key: KeyboardKey::Space,
                },
                &snapshot(n),
            )
        };
        let mut button = node(true, VisibilityState::Visible);
        button.role = SemanticRole::Button;
        button.name = TaintedText::from_untrusted("Go".to_string());
        match decide(button) {
            PolicyDecision::RequireConfirmation(req) => {
                assert!(req.reasons.contains(&RiskReason::FormSubmission), "{req:?}")
            }
            other => panic!("Space on button must confirm submission, got {other:?}"),
        }
        for role in [
            SemanticRole::Checkbox,
            SemanticRole::Radio,
            SemanticRole::Select,
        ] {
            let mut n = node(true, VisibilityState::Visible);
            n.role = role;
            assert_eq!(decide(n), PolicyDecision::AutoAllow, "{role:?}");
        }
        for role in [
            SemanticRole::TextInput { is_password: false },
            SemanticRole::TextArea,
            SemanticRole::Link,
        ] {
            let mut n = node(true, VisibilityState::Visible);
            n.role = role;
            assert_eq!(
                decide(n),
                PolicyDecision::HardDeny(PolicyViolation::NonActionableTarget(1)),
                "{role:?}"
            );
        }
        let mut pw = node(true, VisibilityState::Visible);
        pw.role = SemanticRole::TextInput { is_password: true };
        assert_eq!(
            decide(pw),
            PolicyDecision::HardDeny(PolicyViolation::PasswordFieldForbidden(1))
        );
        let mut disabled = node(true, VisibilityState::Visible);
        disabled.role = SemanticRole::Select;
        disabled.disabled = true;
        assert_eq!(
            decide(disabled),
            PolicyDecision::HardDeny(PolicyViolation::NonActionableTarget(1))
        );
    }
    #[test]
    fn policy_enter_no_live_form_action_prompts_no_submission() {
        // Dot #114 loop2 P2: on the live epochs path
        // the form-action sidecar mirrors dispatch —
        // a text field with no sidecar entry (e.g.
        // disabled default button) submits nothing
        // on Enter / TypeText+Enter, so neither
        // prompts a form-submission confirmation.
        // With a sidecar entry both still confirm.
        // (Legacy no-sidecar evaluation keeps
        // confirming, pinned by the PressKey test
        // above.)
        let mut text = node(true, VisibilityState::Visible);
        text.role = SemanticRole::TextInput { is_password: false };
        text.focused = true;
        let mut observed = observed_snapshot("https://example.test/");
        observed.snapshot.nodes = vec![text.clone()];
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action_epochs(
                epochs(),
                &AgentAction::PressKey {
                    key: KeyboardKey::Enter
                },
                &observed,
            ),
            PolicyDecision::AutoAllow,
            "Enter with no live form action submits nothing"
        );
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action_epochs(
                epochs(),
                &AgentAction::TypeText {
                    node_id: AgentNodeId(1),
                    text: "hello".to_string(),
                    clear_first: false,
                    press_enter: true,
                },
                &observed,
            ),
            PolicyDecision::AutoAllow,
            "TypeText+Enter with no live form action submits nothing"
        );
        let observed = observed_with_form(text, "https://example.test/save");
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        match engine.evaluate_action_epochs(
            epochs(),
            &AgentAction::PressKey {
                key: KeyboardKey::Enter,
            },
            &observed,
        ) {
            PolicyDecision::RequireConfirmation(req) => {
                assert!(req.reasons.contains(&RiskReason::FormSubmission), "{req:?}");
            }
            other => panic!("Enter with a live form action confirms, got {other:?}"),
        }
    }
    fn observed_snapshot(url: &str) -> ObservedSnapshot {
        ObservedSnapshot {
            snapshot: SemanticSnapshot {
                epoch: DomEpoch(1),
                url: url.to_string(),
                title: TaintedText::from_untrusted("Page".to_string()),
                viewport: Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 1280.0,
                    height: 800.0,
                },
                scroll_offset: (0.0, 0.0),
                nodes: Vec::new(),
                has_opaque_canvas_or_webgl: false,
            },
            layout_epoch: LayoutPaintEpoch(1),
            content_valid: true,
            readonly_nodes: Vec::new(),
            form_actions: Vec::new(),
            form_post_bodies: Vec::new(),
            form_post_field_lens: Vec::new(),
            link_destinations: Vec::new(),
        }
    }

    fn observed_with_form(node: SemanticNode, action: &str) -> ObservedSnapshot {
        let mut observed = observed_snapshot("https://example.test/");
        observed.snapshot.nodes = vec![node];
        observed.form_actions = vec![(
            AgentNodeId(1),
            TaintedText::from_untrusted(action.to_string()),
        )];
        observed
    }

    fn epochs() -> SnapshotEpochs {
        SnapshotEpochs {
            dom: DomEpoch(1),
            layout: LayoutPaintEpoch(1),
        }
    }

    #[test]
    fn destination_gate_blocked_origin_link_and_form_hard_denied() {
        // ADR-0082 regression: link click / Enter /
        // form submit previously skipped the
        // blocked-origin hard deny that Navigate
        // enforced.
        let mut session = SessionPolicy::default();
        session
            .blocked_origins
            .insert("https://blocked.test".to_string());
        let mut link = node(true, VisibilityState::Visible);
        link.role = SemanticRole::Link;
        link.focused = true;
        link.href = Some(TaintedText::from_untrusted(
            "https://blocked.test/go".to_string(),
        ));
        let snap = snapshot(link);
        let mut engine = PolicyEngine::new(session.clone());
        assert_eq!(
            engine.evaluate_action(
                DomEpoch(1),
                &AgentAction::Click {
                    node_id: AgentNodeId(1),
                    button: MouseButton::Left,
                },
                &snap,
            ),
            PolicyDecision::HardDeny(PolicyViolation::BlockedOrigin(
                "https://blocked.test".to_string()
            ))
        );
        let mut engine = PolicyEngine::new(session.clone());
        assert_eq!(
            engine.evaluate_action(
                DomEpoch(1),
                &AgentAction::PressKey {
                    key: KeyboardKey::Enter,
                },
                &snap,
            ),
            PolicyDecision::HardDeny(PolicyViolation::BlockedOrigin(
                "https://blocked.test".to_string()
            ))
        );
        // Form submission to a blocked origin, via
        // click, TypeText+Enter, and Enter alike.
        let mut submit = node(true, VisibilityState::Visible);
        submit.focused = true;
        let snap = observed_with_form(submit, "https://blocked.test/submit");
        for action in [
            AgentAction::Click {
                node_id: AgentNodeId(1),
                button: MouseButton::Left,
            },
            AgentAction::PressKey {
                key: KeyboardKey::Enter,
            },
        ] {
            let mut engine = PolicyEngine::new(session.clone());
            assert_eq!(
                engine.evaluate_action_epochs(epochs(), &action, &snap),
                PolicyDecision::HardDeny(PolicyViolation::BlockedOrigin(
                    "https://blocked.test".to_string()
                )),
                "{action:?} to a blocked form action must hard-deny"
            );
        }
        let mut input = node(true, VisibilityState::Visible);
        input.role = SemanticRole::TextInput { is_password: false };
        let mut engine = PolicyEngine::new(session);
        assert_eq!(
            engine.evaluate_action_epochs(
                epochs(),
                &AgentAction::TypeText {
                    node_id: AgentNodeId(1),
                    text: "query".to_string(),
                    clear_first: true,
                    press_enter: true,
                },
                &observed_with_form(input, "https://blocked.test/submit"),
            ),
            PolicyDecision::HardDeny(PolicyViolation::BlockedOrigin(
                "https://blocked.test".to_string()
            ))
        );
    }

    fn observed_with_post_form(
        node: SemanticNode,
        action: &str,
        body_len: usize,
    ) -> ObservedSnapshot {
        let mut observed = observed_with_form(node, action);
        observed.form_post_bodies = vec![(AgentNodeId(1), body_len)];
        observed
    }

    #[test]
    fn form_post_cross_origin_blocked_oversize_and_userinfo_gated() {
        // ADR-0085: POST confirms as a form submission
        // even same-origin and neutrally labelled;
        // cross-origin adds cross-origin + body
        // exfiltration reasons past the unconfirmed
        // limit; blocked origin, over-cap body, and
        // userinfo action hard-deny before IPC.
        let click = AgentAction::Click {
            node_id: AgentNodeId(1),
            button: MouseButton::Left,
        };
        let submit = || {
            let mut node = node(true, VisibilityState::Visible);
            node.role = SemanticRole::Button;
            node.name = TaintedText::from_untrusted("Go".to_string());
            node
        };
        // Same-origin small POST: confirmation with
        // exactly the FormSubmission reason.
        let snap = observed_with_post_form(submit(), "/collect", 12);
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        match engine.evaluate_action_epochs(epochs(), &click, &snap) {
            PolicyDecision::RequireConfirmation(req) => {
                assert_eq!(req.reasons, vec![RiskReason::FormSubmission], "{req:?}");
            }
            other => panic!("same-origin POST must confirm, got {other:?}"),
        }
        // Cross-origin POST with a body past the
        // unconfirmed limit: all three reasons.
        let snap = observed_with_post_form(submit(), "https://other.test/collect", 300);
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        match engine.evaluate_action_epochs(epochs(), &click, &snap) {
            PolicyDecision::RequireConfirmation(req) => {
                assert!(req.reasons.contains(&RiskReason::FormSubmission), "{req:?}");
                assert!(
                    req.reasons
                        .iter()
                        .any(|r| matches!(r, RiskReason::CrossOriginNavigation { .. })),
                    "{req:?}"
                );
                assert!(
                    req.reasons
                        .contains(&RiskReason::SuspectedFormDataExfiltration { body_len: 300 }),
                    "{req:?}"
                );
            }
            other => panic!("cross-origin POST must confirm, got {other:?}"),
        }
        // Blocked origin hard-denies.
        let mut session = SessionPolicy::default();
        session
            .blocked_origins
            .insert("https://blocked.test".to_string());
        let snap = observed_with_post_form(submit(), "https://blocked.test/collect", 12);
        let mut engine = PolicyEngine::new(session);
        assert_eq!(
            engine.evaluate_action_epochs(epochs(), &click, &snap),
            PolicyDecision::HardDeny(PolicyViolation::BlockedOrigin(
                "https://blocked.test".to_string()
            ))
        );
        // Over-cap body hard-denies, same-origin too.
        let over = ipc_proto::types::MAX_FORM_POST_BODY_BYTES + 1;
        let snap = observed_with_post_form(submit(), "/collect", over);
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action_epochs(epochs(), &click, &snap),
            PolicyDecision::HardDeny(PolicyViolation::FormBodyTooLarge {
                body_len: over,
                max: ipc_proto::types::MAX_FORM_POST_BODY_BYTES,
            })
        );
        // Userinfo in the action hard-denies even
        // same-origin.
        let snap = observed_with_post_form(submit(), "https://user@example.test/collect", 12);
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_action_epochs(epochs(), &click, &snap),
            PolicyDecision::HardDeny(PolicyViolation::UserinfoInFormDestination)
        );
        // TypeText+Enter into a POST field: typed text
        // that pushes the body over the cap hard-denies
        // on the proven bound.
        let mut input = node(true, VisibilityState::Visible);
        input.role = SemanticRole::TextInput { is_password: false };
        let snap = observed_with_post_form(input, "/collect", 12);
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        let decision = engine.evaluate_action_epochs(
            epochs(),
            &AgentAction::TypeText {
                node_id: AgentNodeId(1),
                text: "x".repeat(ipc_proto::types::MAX_FORM_POST_BODY_BYTES),
                clear_first: false,
                press_enter: true,
            },
            &snap,
        );
        assert!(
            matches!(
                decision,
                PolicyDecision::HardDeny(PolicyViolation::FormBodyTooLarge { .. })
            ),
            "typed oversize must hard-deny, got {decision:?}"
        );
    }

    #[test]
    fn form_post_typed_body_sized_exactly_at_cap_boundary() {
        // Dot #114 loop1 P2: with the typed field's
        // current encoded length in the sidecar, the
        // 64 KiB cap judges the EXACT final body —
        // field name, separators, and other fields
        // counted — at 65,536 vs 65,537, for
        // clear-first replacement (long value replaced
        // by a short one is not falsely refused) and
        // append alike.
        let max = ipc_proto::types::MAX_FORM_POST_BODY_BYTES;
        let decide = |body_len: usize, old_len: usize, typed: String, clear_first: bool| {
            let mut input = node(true, VisibilityState::Visible);
            input.role = SemanticRole::TextInput { is_password: false };
            let mut snap = observed_with_post_form(input, "/collect", body_len);
            snap.form_post_field_lens = vec![(AgentNodeId(1), old_len)];
            let mut engine = PolicyEngine::new(SessionPolicy::default());
            engine.evaluate_action_epochs(
                epochs(),
                &AgentAction::TypeText {
                    node_id: AgentNodeId(1),
                    text: typed,
                    clear_first,
                    press_enter: true,
                },
                &snap,
            )
        };
        // Clear-first: body 100 with old value 90, so
        // 10 bytes of overhead; typed max-10 lands
        // exactly on the cap and confirms, one more
        // byte hard-denies with the exact total.
        assert!(
            matches!(
                decide(100, 90, "x".repeat(max - 10), true),
                PolicyDecision::RequireConfirmation(_)
            ),
            "exactly {max} bytes must not hard-deny"
        );
        assert_eq!(
            decide(100, 90, "x".repeat(max - 9), true),
            PolicyDecision::HardDeny(PolicyViolation::FormBodyTooLarge {
                body_len: max + 1,
                max,
            })
        );
        // Long old value replaced by a short one:
        // snapshot body is over the cap, final body
        // is 11 bytes — allowed to confirm.
        assert!(
            matches!(
                decide(70_000, 69_990, "x".to_string(), true),
                PolicyDecision::RequireConfirmation(_)
            ),
            "long-to-short replacement must not hard-deny"
        );
        // Append: body grows by exactly the typed
        // encoded length.
        assert!(
            matches!(
                decide(max - 6, 10, "x".repeat(6), false),
                PolicyDecision::RequireConfirmation(_)
            ),
            "append landing exactly on the cap must not hard-deny"
        );
        assert_eq!(
            decide(max - 6, 10, "x".repeat(7), false),
            PolicyDecision::HardDeny(PolicyViolation::FormBodyTooLarge {
                body_len: max + 1,
                max,
            })
        );
    }

    #[test]
    fn destination_gate_cross_origin_form_submit_confirms_with_both_reasons() {
        let mut submit = node(true, VisibilityState::Visible);
        submit.name = TaintedText::from_untrusted("Go".to_string());
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        match engine.evaluate_action_epochs(
            epochs(),
            &AgentAction::Click {
                node_id: AgentNodeId(1),
                button: MouseButton::Left,
            },
            &observed_with_form(submit, "https://other.test/submit"),
        ) {
            PolicyDecision::RequireConfirmation(req) => {
                assert!(req.reasons.contains(&RiskReason::FormSubmission), "{req:?}");
                assert!(
                    req.reasons
                        .iter()
                        .any(|r| matches!(r, RiskReason::CrossOriginNavigation { .. })),
                    "{req:?}"
                );
            }
            other => panic!("cross-origin submit click must confirm, got {other:?}"),
        }
        // Same-origin submit click still confirms as a
        // form submission (neutral label, ADR-0082).
        let mut submit = node(true, VisibilityState::Visible);
        submit.name = TaintedText::from_untrusted("Go".to_string());
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        match engine.evaluate_action_epochs(
            epochs(),
            &AgentAction::Click {
                node_id: AgentNodeId(1),
                button: MouseButton::Left,
            },
            &observed_with_form(submit, "/submit"),
        ) {
            PolicyDecision::RequireConfirmation(req) => {
                assert_eq!(req.reasons, vec![RiskReason::FormSubmission]);
            }
            other => panic!("same-origin submit click must confirm, got {other:?}"),
        }
    }

    #[test]
    fn destination_gate_full_url_and_final_get_query_exfiltration_confirms() {
        // Dot #107 loop1 P2 x2: policy evaluated only
        // the 512-char-truncated href/action, and the
        // bare action query without submitted fields —
        // a long path could hide a >256-byte exfiltration
        // query past the truncation. The sidecars now
        // carry the whole href and the final submission
        // URL (encoded fields included).
        let long_path = "a".repeat(600);
        let blob = "b".repeat(300);
        // Link: snapshot href truncated at 512 (no query
        // visible), sidecar whole.
        let mut link = node(true, VisibilityState::Visible);
        link.role = SemanticRole::Link;
        let full_href = format!("https://other.test/{long_path}?dump={blob}");
        link.href = Some(TaintedText::from_untrusted(
            full_href.chars().take(512).collect(),
        ));
        let mut observed = observed_snapshot("https://example.test/");
        observed.snapshot.nodes = vec![link];
        observed.link_destinations = vec![(AgentNodeId(1), TaintedText::from_untrusted(full_href))];
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        match engine.evaluate_action_epochs(
            epochs(),
            &AgentAction::Click {
                node_id: AgentNodeId(1),
                button: MouseButton::Left,
            },
            &observed,
        ) {
            PolicyDecision::RequireConfirmation(req) => assert!(
                req.reasons.iter().any(|r| matches!(
                    r,
                    RiskReason::SuspectedUrlExfiltration { query_len } if *query_len > 256
                )),
                "full href query must warn: {req:?}"
            ),
            other => panic!("long-query link click must confirm, got {other:?}"),
        }
        // Form: bare action has no query at all; the
        // final submission URL carries the encoded
        // field payload past the threshold.
        let mut submit = node(true, VisibilityState::Visible);
        submit.name = TaintedText::from_untrusted("Go".to_string());
        let final_url = format!("https://other.test/{long_path}?data={blob}");
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        match engine.evaluate_action_epochs(
            epochs(),
            &AgentAction::Click {
                node_id: AgentNodeId(1),
                button: MouseButton::Left,
            },
            &observed_with_form(submit, &final_url),
        ) {
            PolicyDecision::RequireConfirmation(req) => assert!(
                req.reasons.iter().any(|r| matches!(
                    r,
                    RiskReason::SuspectedUrlExfiltration { query_len } if *query_len > 256
                )),
                "final GET query must warn: {req:?}"
            ),
            other => panic!("long-query submit click must confirm, got {other:?}"),
        }
    }

    #[test]
    fn type_text_enter_final_query_crossing_threshold_after_encoding_confirms() {
        // Dot #107 loop2 P2: the snapshot submission URL
        // carries the OLD field value (query 202 bytes,
        // under the 256 threshold); TypeText+Enter
        // submits the new value. 30 '/' encode to 90
        // bytes, so the final query crosses only after
        // typing + encoding — the exfiltration warning
        // must still fire.
        let mut input = node(true, VisibilityState::Visible);
        input.role = SemanticRole::TextInput { is_password: false };
        let snapshot_url = format!("https://other.test/submit?q={}", "a".repeat(200));
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        match engine.evaluate_action_epochs(
            epochs(),
            &AgentAction::TypeText {
                node_id: AgentNodeId(1),
                text: "/".repeat(30),
                clear_first: false,
                press_enter: true,
            },
            &observed_with_form(input.clone(), &snapshot_url),
        ) {
            PolicyDecision::RequireConfirmation(req) => assert!(
                req.reasons.iter().any(|r| matches!(
                    r,
                    RiskReason::SuspectedUrlExfiltration { query_len } if *query_len > 256
                )),
                "typed+encoded final query must warn: {req:?}"
            ),
            other => panic!("TypeText+Enter long final query must confirm, got {other:?}"),
        }
        // Short typed text stays under the threshold: no
        // exfiltration reason (form/cross-origin still
        // confirm as before).
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        match engine.evaluate_action_epochs(
            epochs(),
            &AgentAction::TypeText {
                node_id: AgentNodeId(1),
                text: "hi".to_string(),
                clear_first: false,
                press_enter: true,
            },
            &observed_with_form(input, &snapshot_url),
        ) {
            PolicyDecision::RequireConfirmation(req) => assert!(
                !req.reasons
                    .iter()
                    .any(|r| matches!(r, RiskReason::SuspectedUrlExfiltration { .. })),
                "short final query must not warn: {req:?}"
            ),
            other => panic!("TypeText+Enter must confirm, got {other:?}"),
        }
    }

    #[test]
    fn history_traversal_same_origin_and_bound_auto_allow_cross_origin_confirms() {
        let observed = observed_snapshot("https://example.test/page2");
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_history_traversal(
                "go_back",
                Some("https://example.test/page1"),
                &observed,
            ),
            PolicyDecision::AutoAllow
        );
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_history_traversal("go_forward", None, &observed),
            PolicyDecision::AutoAllow,
            "history bound is a no-op within budget"
        );
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_history_traversal("go_back", Some("about:blank"), &observed),
            PolicyDecision::AutoAllow
        );
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        match engine.evaluate_history_traversal(
            "go_back",
            Some("https://other.test/page1"),
            &observed,
        ) {
            PolicyDecision::RequireConfirmation(req) => {
                assert_eq!(req.approval_key.action_kind, "go_back");
                assert_eq!(req.approval_key.epoch, DomEpoch(1));
                assert_eq!(req.approval_key.layout_epoch, LayoutPaintEpoch(1));
                assert!(
                    req.reasons
                        .iter()
                        .any(|r| matches!(r, RiskReason::CrossOriginNavigation { .. })),
                    "{req:?}"
                );
            }
            other => panic!("cross-origin history target must confirm, got {other:?}"),
        }
    }

    #[test]
    fn history_traversal_blocked_restricted_and_invalidated_hard_denied() {
        let observed = observed_snapshot("https://example.test/page2");
        let mut session = SessionPolicy::default();
        session
            .blocked_origins
            .insert("https://blocked.test".to_string());
        let mut engine = PolicyEngine::new(session);
        assert_eq!(
            engine.evaluate_history_traversal(
                "go_back",
                Some("https://blocked.test/page1"),
                &observed,
            ),
            PolicyDecision::HardDeny(PolicyViolation::BlockedOrigin(
                "https://blocked.test".to_string()
            ))
        );
        let mut session = SessionPolicy::default();
        session.restricted_origin = Some("https://example.test".to_string());
        let mut engine = PolicyEngine::new(session);
        assert_eq!(
            engine.evaluate_history_traversal(
                "go_forward",
                Some("https://other.test/page3"),
                &observed,
            ),
            PolicyDecision::HardDeny(PolicyViolation::RestrictedOrigin)
        );
        // Invalidated content (epoch advance without a
        // fresh tree) denies even a same-origin target.
        let mut invalidated = observed_snapshot("https://example.test/page2");
        invalidated.content_valid = false;
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_history_traversal(
                "reload",
                Some("https://example.test/page2"),
                &invalidated,
            ),
            PolicyDecision::HardDeny(PolicyViolation::SnapshotContentInvalidated {
                dom: 1,
                layout: 1,
            })
        );
        // Budget binds history like every other action.
        let mut session = SessionPolicy::default();
        session.max_actions_per_turn = 0;
        let mut engine = PolicyEngine::new(session);
        assert_eq!(
            engine.evaluate_history_traversal("go_back", None, &observed),
            PolicyDecision::HardDeny(PolicyViolation::ActionBudgetExceeded(0))
        );
    }

    #[test]
    fn page_history_traversal_kinds_evaluate_like_agent_kinds() {
        // ADR-0091: page_go_back / page_go_forward carry
        // distinct approval attribution; the destination
        // gate itself is unchanged (same-origin allows,
        // cross-origin confirms — the page dispatch
        // layer turns that confirmation into a deny,
        // restricted hard-denies).
        let observed = observed_snapshot("https://example.test/page2#two");
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_history_traversal(
                "page_go_back",
                Some("https://example.test/page2#one"),
                &observed,
            ),
            PolicyDecision::AutoAllow
        );
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        match engine.evaluate_history_traversal(
            "page_go_forward",
            Some("https://other.test/page3"),
            &observed,
        ) {
            PolicyDecision::RequireConfirmation(req) => {
                assert_eq!(req.approval_key.action_kind, "page_go_forward");
            }
            other => panic!("cross-origin page target must confirm, got {other:?}"),
        }
        let mut session = SessionPolicy::default();
        session.restricted_origin = Some("https://example.test".to_string());
        let mut engine = PolicyEngine::new(session);
        assert_eq!(
            engine.evaluate_history_traversal(
                "page_go_back",
                Some("https://other.test/page1"),
                &observed,
            ),
            PolicyDecision::HardDeny(PolicyViolation::RestrictedOrigin)
        );
        // Userinfo history targets hard-deny for page
        // traversal exactly like agent traversal.
        let mut engine = PolicyEngine::new(SessionPolicy::default());
        assert_eq!(
            engine.evaluate_history_traversal(
                "page_go_back",
                Some("https://user@example.test/page1"),
                &observed,
            ),
            PolicyDecision::HardDeny(PolicyViolation::UserinfoInHistoryTarget)
        );
    }

    #[test]
    fn navigation_gate_issues_blocked_approved_and_restricted() {
        let mut session = SessionPolicy::default();
        session
            .blocked_origins
            .insert("https://evil.example".to_string());
        session.restricted_origin = Some("http://127.0.0.1:49152".to_string());
        let engine = PolicyEngine::new(session);
        let gate = engine.navigation_gate(Some("http://127.0.0.1:49152/page.html"));
        assert_eq!(gate.blocked_origins, vec!["https://evil.example"]);
        assert_eq!(
            gate.restricted_origin.as_deref(),
            Some("http://127.0.0.1:49152")
        );
        assert_eq!(gate.from_origin.as_deref(), Some("http://127.0.0.1:49152"));
        assert!(gate
            .approved_origins
            .contains(&"http://127.0.0.1:49152".to_string()));
        assert_eq!(gate.max_unconfirmed_query_len, 256);
        // Opaque from-url approves nothing extra.
        let gate = engine.navigation_gate(Some("about:blank"));
        assert_eq!(gate.from_origin, None);
    }
    #[test]
    fn enter_descendant_inside_link_gates_activation_destination() {
        // ADR-0086: Enter on a button/checkbox inside
        // an `<a href>` dispatches a click that
        // activates the ancestor link, so policy gates
        // the sidecar activation destination for those
        // roles too — blocked hard-denies, cross-origin
        // confirms, never auto-allows as a plain toggle.
        for role in [
            SemanticRole::Button,
            SemanticRole::Checkbox,
            SemanticRole::Radio,
        ] {
            let mut descendant = node(true, VisibilityState::Visible);
            descendant.role = role;
            descendant.focused = true;
            let mut observed = observed_snapshot("https://example.test/");
            observed.snapshot.nodes = vec![descendant];
            observed.link_destinations = vec![(
                AgentNodeId(1),
                TaintedText::from_untrusted("https://other.test/go".to_string()),
            )];
            let mut engine = PolicyEngine::new(SessionPolicy::default());
            match engine.evaluate_action_epochs(
                epochs(),
                &AgentAction::PressKey {
                    key: KeyboardKey::Enter,
                },
                &observed,
            ) {
                PolicyDecision::RequireConfirmation(req) => assert!(
                    req.reasons
                        .iter()
                        .any(|r| matches!(r, RiskReason::CrossOriginNavigation { .. })),
                    "{role:?} Enter inside cross-origin link must confirm: {req:?}"
                ),
                other => panic!("{role:?} Enter inside link must confirm, got {other:?}"),
            }
            let mut session = SessionPolicy::default();
            session
                .blocked_origins
                .insert("https://other.test".to_string());
            let mut engine = PolicyEngine::new(session);
            assert_eq!(
                engine.evaluate_action_epochs(
                    epochs(),
                    &AgentAction::PressKey {
                        key: KeyboardKey::Enter,
                    },
                    &observed,
                ),
                PolicyDecision::HardDeny(PolicyViolation::BlockedOrigin(
                    "https://other.test".to_string()
                )),
                "{role:?} Enter inside blocked link must hard-deny"
            );
        }
    }
}
