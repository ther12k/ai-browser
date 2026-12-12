use ipc_proto::messages::AgentAction;
use ipc_proto::types::{
    AgentNodeId, DomEpoch, SemanticNode, SemanticRole, SemanticSnapshot, VisibilityState,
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
    #[error("agent cannot read or type into password fields (node #{0})")]
    PasswordFieldForbidden(u32),
    #[error("target node #{0} missing from current verified snapshot")]
    UnknownNode(u32),
    #[error("target node #{0} is not interactive, disabled, or occluded")]
    NonActionableTarget(u32),
    #[error("snapshot epoch mismatch: action={action}, latest={latest}")]
    StaleSnapshotEpoch { action: u64, latest: u64 },
    #[error("per-turn agent action limit ({0}) exceeded")]
    ActionBudgetExceeded(u32),
    #[error("capture viewport {0}x{1} exceeds the raster caps")]
    CaptureViewportTooLarge(u32, u32),
}

#[derive(Debug, Clone)]
pub struct SessionPolicy {
    pub task_origin: Option<String>,
    pub allowed_origins: HashSet<String>,
    pub blocked_origins: HashSet<String>,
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
                target_node: None,
                action_kind: "navigate",
            },
            format!("Navigate to {target_url}"),
            reasons,
        )
    }

    pub fn evaluate_action(
        &mut self,
        expected_epoch: DomEpoch,
        action: &AgentAction,
        snapshot: &SemanticSnapshot,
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

        let node_map: HashMap<AgentNodeId, &SemanticNode> =
            snapshot.nodes.iter().map(|n| (n.id, n)).collect();

        let (target_id, action_kind) = match action {
            AgentAction::Click { node_id, .. } => (*node_id, "click"),
            AgentAction::TypeText { node_id, .. } => (*node_id, "type_text"),
            AgentAction::SelectOption { node_id, .. } => (*node_id, "select_option"),
            AgentAction::ScrollToNode { node_id } => (*node_id, "scroll_to_node"),
            AgentAction::Focus { node_id } => (*node_id, "focus"),
            AgentAction::ScrollBy { .. } => unreachable!(),
        };

        let Some(node) = node_map.get(&target_id).copied() else {
            return PolicyDecision::HardDeny(PolicyViolation::UnknownNode(target_id.0));
        };

        if matches!(node.role, SemanticRole::TextInput { is_password: true }) {
            return PolicyDecision::HardDeny(PolicyViolation::PasswordFieldForbidden(target_id.0));
        }
        if node.disabled
            || matches!(node.visibility, VisibilityState::FullyOccluded)
            || (!node.interactive && !matches!(action, AgentAction::ScrollToNode { .. }))
        {
            return PolicyDecision::HardDeny(PolicyViolation::NonActionableTarget(target_id.0));
        }

        if matches!(
            action,
            AgentAction::ScrollToNode { .. } | AgentAction::Focus { .. }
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
