use ipc_proto::messages::{AgentAction, KeyboardKey};
use ipc_proto::types::{
    AgentNodeId, DomEpoch, FrameOrigin, FrameProvenance, LayoutPaintEpoch, ObservedSnapshot,
    ProvenanceError, SemanticNode, SemanticRole, SemanticSnapshot, SnapshotEpochs, VisibilityState,
};
use std::collections::{HashMap, HashSet};
use url::Url;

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

pub struct PolicyEngine {
    policy: SessionPolicy,
    actions_this_turn: u32,
    granted_approvals: HashSet<ApprovalKey>,
}

impl PolicyEngine {
    pub fn new(policy: SessionPolicy) -> Self {
        Self {
            policy,
            actions_this_turn: 0,
            granted_approvals: HashSet::new(),
        }
    }

    pub fn reset_turn_budget(&mut self) {
        self.actions_this_turn = 0;
        self.granted_approvals.clear();
    }

    pub fn record_user_approval(&mut self, key: ApprovalKey) {
        self.granted_approvals.insert(key);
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

        if !matches!(parsed.scheme(), "http" | "https") {
            return PolicyDecision::HardDeny(PolicyViolation::ForbiddenScheme(
                parsed.scheme().to_string(),
            ));
        }

        let to_origin = parsed.origin().ascii_serialization();
        if self.policy.blocked_origins.contains(&to_origin) {
            return PolicyDecision::HardDeny(PolicyViolation::BlockedOrigin(to_origin));
        }
        if let Some(restricted) = &self.policy.restricted_origin {
            if to_origin != *restricted
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return PolicyDecision::HardDeny(PolicyViolation::RestrictedOrigin);
            }
        }

        let mut reasons = Vec::new();
        let from_origin = current_snapshot
            .and_then(|s| Url::parse(&s.url).ok())
            .map(|u| u.origin().ascii_serialization())
            .or_else(|| self.policy.task_origin.clone());

        let is_cross_origin = from_origin
            .as_deref()
            .map(|from| from != to_origin && !self.policy.allowed_origins.contains(&to_origin))
            .unwrap_or(false);

        if is_cross_origin {
            reasons.push(RiskReason::CrossOriginNavigation {
                from_origin: from_origin.unwrap_or_default(),
                to_origin: to_origin.clone(),
            });
        }

        if let Some(q) = parsed.query() {
            if is_cross_origin && q.len() > self.policy.max_unconfirmed_query_len {
                reasons.push(RiskReason::SuspectedUrlExfiltration { query_len: q.len() });
            }
        }

        let epoch = current_snapshot.map(|s| s.epoch).unwrap_or(DomEpoch(0));
        self.finalize_decision(
            ApprovalKey {
                epoch,
                layout_epoch: LayoutPaintEpoch(0),
                target_node: None,
                action_kind: "navigate",
            },
            format!("Navigate to {target_url}"),
            reasons,
        )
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
        // Legacy path carries no readonly set; it also
        // cannot name a layout epoch, so live dispatch
        // through it fails closed at the renderer
        // (ADR-0070) and readonly typing is still refused
        // there (`NodeReadOnly`, ADR-0073).
        self.evaluate_action_inner(expected_epoch, None, action, snapshot, &[])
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
            &observed.readonly_nodes,
        )
    }

    fn evaluate_action_inner(
        &mut self,
        expected_epoch: DomEpoch,
        layout_epoch: Option<LayoutPaintEpoch>,
        action: &AgentAction,
        snapshot: &SemanticSnapshot,
        readonly_nodes: &[AgentNodeId],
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
            if *key == KeyboardKey::Enter {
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
                        SemanticRole::TextInput { .. } => {
                            reasons.push(RiskReason::FormSubmission);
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
                            if let Some(href) = &node.href {
                                if let Ok(dest) = Url::parse(&snapshot.url)
                                    .and_then(|b| b.join(href.as_untrusted_str()))
                                {
                                    if !matches!(dest.scheme(), "http" | "https") {
                                        return PolicyDecision::HardDeny(
                                            PolicyViolation::ForbiddenScheme(
                                                dest.scheme().to_string(),
                                            ),
                                        );
                                    }
                                    let to = dest.origin().ascii_serialization();
                                    if let Some(restricted) = &self.policy.restricted_origin {
                                        if to != *restricted
                                            || !dest.username().is_empty()
                                            || dest.password().is_some()
                                        {
                                            return PolicyDecision::HardDeny(
                                                PolicyViolation::RestrictedOrigin,
                                            );
                                        }
                                    }
                                    // Cross-origin Enter activation
                                    // confirms like a click.
                                    if let Ok(base) = Url::parse(&snapshot.url) {
                                        let from = base.origin().ascii_serialization();
                                        if from != to && !self.policy.allowed_origins.contains(&to)
                                        {
                                            reasons.push(RiskReason::CrossOriginNavigation {
                                                from_origin: from,
                                                to_origin: to,
                                            });
                                        }
                                    }
                                }
                            }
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
                    action_kind: "press_key",
                },
                format!("PressKey {key:?}"),
                reasons,
            );
        }

        let node_map: HashMap<AgentNodeId, &SemanticNode> =
            snapshot.nodes.iter().map(|n| (n.id, n)).collect();

        let (target_id, action_kind) = match action {
            AgentAction::Click { node_id, .. } => (*node_id, "click"),
            AgentAction::TypeText { node_id, .. } => (*node_id, "type_text"),
            AgentAction::SelectOption { node_id, .. } => (*node_id, "select_option"),
            AgentAction::ScrollToNode { node_id } => (*node_id, "scroll_to_node"),
            AgentAction::ScrollContainer { node_id, .. } => (*node_id, "scroll_container"),
            AgentAction::Focus { node_id } => (*node_id, "focus"),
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
                    AgentAction::ScrollToNode { .. } | AgentAction::ScrollContainer { .. }
                ))
        {
            return PolicyDecision::HardDeny(PolicyViolation::NonActionableTarget(target_id.0));
        }
        // PR4: occlusion-aware actionability from the
        // snapshot. A target a human could not click at
        // the observed epoch — transparent overlay,
        // clipped, offscreen, hidden — is hard-denied for
        // every action that acts on it, Focus included.
        // ScrollToNode is exempt: its purpose is to make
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
                AgentAction::ScrollToNode { .. } | AgentAction::ScrollContainer { .. }
            )
        {
            return PolicyDecision::HardDeny(PolicyViolation::NonActionableTarget(target_id.0));
        }

        if matches!(
            action,
            AgentAction::ScrollToNode { .. }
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

                if let Some(href) = &node.href {
                    if let (Ok(base), Ok(dest)) = (
                        Url::parse(&snapshot.url),
                        Url::parse(&snapshot.url).and_then(|b| b.join(href.as_untrusted_str())),
                    ) {
                        if !matches!(dest.scheme(), "http" | "https") {
                            return PolicyDecision::HardDeny(PolicyViolation::ForbiddenScheme(
                                dest.scheme().to_string(),
                            ));
                        }
                        let from = base.origin().ascii_serialization();
                        let to = dest.origin().ascii_serialization();
                        if let Some(restricted) = &self.policy.restricted_origin {
                            if to != *restricted
                                || !dest.username().is_empty()
                                || dest.password().is_some()
                            {
                                return PolicyDecision::HardDeny(PolicyViolation::RestrictedOrigin);
                            }
                        }
                        if from != to && !self.policy.allowed_origins.contains(&to) {
                            reasons.push(RiskReason::CrossOriginNavigation {
                                from_origin: from,
                                to_origin: to,
                            });
                        }
                    }
                }
            }
            AgentAction::TypeText {
                text, press_enter, ..
            } => {
                if *press_enter {
                    reasons.push(RiskReason::FormSubmission);
                }
                if looks_like_sensitive_secret(text) {
                    reasons.push(RiskReason::SensitiveTextPayload);
                }
            }
            AgentAction::SelectOption { .. } => {}
            _ => {}
        }

        let summary = format!(
            "{} on {:?} \"{}\" (node #{})",
            action_kind,
            node.role,
            node.name.as_untrusted_str(),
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
}
