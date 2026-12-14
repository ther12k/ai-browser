use ipc_proto::messages::{AgentAction, ShellToRenderer};
use ipc_proto::types::{
    DomEpoch, LayoutPaintEpoch, ObservedSnapshot, SemanticSnapshot, SnapshotEpochs,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::audit::{ApprovalSource, AuditOutcome};
use crate::policy::{
    agent_action_kind, ApprovalRequest, PolicyDecision, PolicyEngine, PolicyViolation,
};

pub struct ModalPrompt {
    pub request: ApprovalRequest,
    pub responder: oneshot::Sender<bool>,
}

#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error("blocked by policy: {0}")]
    Denied(#[from] PolicyViolation),
    #[error("user rejected action in confirmation modal")]
    UserRejected,
    #[error("shell confirmation UI channel closed")]
    UiUnavailable,
    #[error("page navigation requires confirmation and cannot prompt")]
    PageConfirmationRequired,
}

#[derive(Clone, Copy)]
enum DecisionStage {
    BeforeModal,
    AfterApproval,
    NoModal,
}

// A successful recheck after confirmation is not a separate auto-approval.
fn audit_decision(
    policy: &PolicyEngine,
    decision: &PolicyDecision,
    kind: &'static str,
    stage: DecisionStage,
) {
    match decision {
        PolicyDecision::AutoAllow if !matches!(stage, DecisionStage::AfterApproval) => {
            policy.record_audit(
                ApprovalSource::AgentAutoAllow,
                AuditOutcome::AutoAllowed,
                kind,
            );
        }
        PolicyDecision::HardDeny(_) => {
            policy.record_audit(ApprovalSource::PolicyHardDeny, AuditOutcome::Denied, kind);
        }
        PolicyDecision::RequireConfirmation(_) if !matches!(stage, DecisionStage::BeforeModal) => {
            policy.record_audit(ApprovalSource::PolicyHardDeny, AuditOutcome::Denied, kind);
        }
        _ => {}
    }
}

async fn confirm(
    policy: &PolicyEngine,
    modal_tx: &mpsc::Sender<ModalPrompt>,
    request: ApprovalRequest,
    kind: &'static str,
) -> Result<(), DispatchError> {
    let (tx, rx) = oneshot::channel();
    let decision = if modal_tx
        .send(ModalPrompt {
            request,
            responder: tx,
        })
        .await
        .is_ok()
    {
        rx.await.ok()
    } else {
        None
    };
    // No answer (channel closed, incl. GUI dropping a stale
    // approval) is not a human/harness voice (Dot #159 P2-01).
    let (source, outcome, result) = match decision {
        Some(true) => (None, AuditOutcome::Approved, Ok(())),
        Some(false) => (
            None,
            AuditOutcome::Rejected,
            Err(DispatchError::UserRejected),
        ),
        None => (
            Some(ApprovalSource::ChannelUnavailable),
            AuditOutcome::Denied,
            Err(DispatchError::UiUnavailable),
        ),
    };
    match source {
        Some(source) => policy.record_audit(source, outcome, kind),
        None => policy.record_confirmation(outcome, kind),
    }
    result
}

/// Evaluates an `AgentAction` against a live `watch::Receiver<SemanticSnapshot>` so any
/// DOM mutation while the modal is open fails immediately with `StaleSnapshotEpoch`
/// before `ipc_send` is ever invoked (airtight TOCTOU protection).
pub async fn dispatch_gated_action(
    policy: &mut PolicyEngine,
    expected_epoch: DomEpoch,
    action: AgentAction,
    latest_snapshot_rx: &watch::Receiver<SemanticSnapshot>,
    modal_tx: &mpsc::Sender<ModalPrompt>,
    ipc_send: impl FnOnce(ShellToRenderer),
) -> Result<(), DispatchError> {
    let initial_decision = {
        let snap = latest_snapshot_rx.borrow();
        policy.evaluate_action(expected_epoch, &action, &snap)
    };
    let kind = agent_action_kind(&action);
    audit_decision(policy, &initial_decision, kind, DecisionStage::BeforeModal);

    match initial_decision {
        PolicyDecision::AutoAllow => {
            ipc_send(ShellToRenderer::PerformAction {
                expected_epoch,
                gate: policy.navigation_gate(Some(&latest_snapshot_rx.borrow().url)),
                // Legacy DOM-only dispatch cannot name a
                // layout epoch; 0 never matches a live
                // renderer (starts at 1), so this path fails
                // closed at dispatch (ADR-0070). Live code
                // uses `dispatch_gated_action_epochs`.
                expected_layout_epoch: LayoutPaintEpoch(0),
                action,
            });
            Ok(())
        }
        PolicyDecision::HardDeny(violation) => Err(DispatchError::Denied(violation)),
        PolicyDecision::RequireConfirmation(req) => {
            let approval_key = req.approval_key.clone();
            confirm(policy, modal_tx, req, approval_key.action_kind).await?;

            // Re-borrow the live snapshot AFTER user confirmation to defeat TOCTOU swaps.
            policy.record_user_approval(approval_key);
            let live_decision = {
                let live_snap = latest_snapshot_rx.borrow();
                policy.evaluate_action(expected_epoch, &action, &live_snap)
            };
            audit_decision(policy, &live_decision, kind, DecisionStage::AfterApproval);

            match live_decision {
                PolicyDecision::AutoAllow => {
                    ipc_send(ShellToRenderer::PerformAction {
                        expected_epoch,
                        expected_layout_epoch: LayoutPaintEpoch(0),
                        gate: policy.navigation_gate(Some(&latest_snapshot_rx.borrow().url)),
                        action,
                    });
                    Ok(())
                }
                PolicyDecision::HardDeny(v) => Err(DispatchError::Denied(v)),
                PolicyDecision::RequireConfirmation(_) => Err(DispatchError::UserRejected),
            }
        }
    }
}

/// Paired-epoch [`dispatch_gated_action`] (ADR-0070): the
/// live observed snapshot carries its layout/paint epoch,
/// policy verifies both halves before the modal and again
/// after confirmation (a human scroll while the modal is
/// open therefore denies), and the IPC message names both
/// epochs for the renderer's own re-check.
pub async fn dispatch_gated_action_epochs(
    policy: &mut PolicyEngine,
    expected: SnapshotEpochs,
    action: AgentAction,
    latest_snapshot_rx: &watch::Receiver<ObservedSnapshot>,
    modal_tx: &mpsc::Sender<ModalPrompt>,
    ipc_send: impl FnOnce(ShellToRenderer),
) -> Result<(), DispatchError> {
    let initial_decision = {
        let observed = latest_snapshot_rx.borrow();
        policy.evaluate_action_epochs(expected, &action, &observed)
    };
    let kind = agent_action_kind(&action);
    audit_decision(policy, &initial_decision, kind, DecisionStage::BeforeModal);

    match initial_decision {
        PolicyDecision::AutoAllow => {
            ipc_send(ShellToRenderer::PerformAction {
                expected_epoch: expected.dom,
                expected_layout_epoch: expected.layout,
                gate: policy.navigation_gate(Some(&latest_snapshot_rx.borrow().snapshot.url)),
                action,
            });
            Ok(())
        }
        PolicyDecision::HardDeny(violation) => Err(DispatchError::Denied(violation)),
        PolicyDecision::RequireConfirmation(req) => {
            let approval_key = req.approval_key.clone();
            confirm(policy, modal_tx, req, approval_key.action_kind).await?;

            policy.record_user_approval(approval_key);
            let live_decision = {
                let observed = latest_snapshot_rx.borrow();
                policy.evaluate_action_epochs(expected, &action, &observed)
            };
            audit_decision(policy, &live_decision, kind, DecisionStage::AfterApproval);

            match live_decision {
                PolicyDecision::AutoAllow => {
                    ipc_send(ShellToRenderer::PerformAction {
                        expected_epoch: expected.dom,
                        expected_layout_epoch: expected.layout,
                        gate: policy
                            .navigation_gate(Some(&latest_snapshot_rx.borrow().snapshot.url)),
                        action,
                    });
                    Ok(())
                }
                PolicyDecision::HardDeny(v) => Err(DispatchError::Denied(v)),
                PolicyDecision::RequireConfirmation(_) => Err(DispatchError::UserRejected),
            }
        }
    }
}

/// Paired-epoch [`dispatch_gated_capture`] (ADR-0070).
pub fn dispatch_gated_capture_epochs(
    policy: &mut PolicyEngine,
    expected: SnapshotEpochs,
    viewport_width: u32,
    viewport_height: u32,
    scale: f32,
    latest_snapshot_rx: &watch::Receiver<ObservedSnapshot>,
    ipc_send: impl FnOnce(ShellToRenderer),
) -> Result<(), DispatchError> {
    let decision = {
        let observed = latest_snapshot_rx.borrow();
        policy.evaluate_capture_epochs(expected, &observed, viewport_width, viewport_height, scale)
    };
    audit_decision(policy, &decision, "capture", DecisionStage::NoModal);
    match decision {
        PolicyDecision::AutoAllow => {
            ipc_send(ShellToRenderer::CaptureFramePng {
                expected_epoch: expected.dom,
                expected_layout_epoch: expected.layout,
                viewport_width,
                viewport_height,
                scale,
            });
            Ok(())
        }
        PolicyDecision::HardDeny(violation) => Err(DispatchError::Denied(violation)),
        PolicyDecision::RequireConfirmation(_) => Err(DispatchError::UserRejected),
    }
}

/// Evaluates a `Navigate` command with the same live modal confirmation flow.
pub async fn dispatch_gated_navigate(
    policy: &mut PolicyEngine,
    url: String,
    latest_snapshot_rx: &watch::Receiver<ObservedSnapshot>,
    modal_tx: &mpsc::Sender<ModalPrompt>,
    ipc_send: impl FnOnce(ShellToRenderer),
) -> Result<(), DispatchError> {
    let initial_decision = {
        let observed = latest_snapshot_rx.borrow();
        policy.evaluate_navigate(&url, Some(&observed.snapshot))
    };
    let kind = "navigate";
    audit_decision(policy, &initial_decision, kind, DecisionStage::BeforeModal);

    match initial_decision {
        PolicyDecision::AutoAllow => {
            ipc_send(ShellToRenderer::Navigate {
                gate: policy.navigation_gate(Some(&latest_snapshot_rx.borrow().snapshot.url)),
                url,
            });
            Ok(())
        }
        PolicyDecision::HardDeny(v) => Err(DispatchError::Denied(v)),
        PolicyDecision::RequireConfirmation(req) => {
            let approval_key = req.approval_key.clone();
            confirm(policy, modal_tx, req, kind).await?;

            policy.record_user_approval(approval_key);
            let live_decision = {
                let observed = latest_snapshot_rx.borrow();
                policy.evaluate_navigate(&url, Some(&observed.snapshot))
            };
            audit_decision(policy, &live_decision, kind, DecisionStage::AfterApproval);
            match live_decision {
                PolicyDecision::AutoAllow => {
                    ipc_send(ShellToRenderer::Navigate {
                        gate: policy
                            .navigation_gate(Some(&latest_snapshot_rx.borrow().snapshot.url)),
                        url,
                    });
                    Ok(())
                }
                PolicyDecision::HardDeny(v) => Err(DispatchError::Denied(v)),
                PolicyDecision::RequireConfirmation(_) => Err(DispatchError::UserRejected),
            }
        }
    }
}

/// Evaluates a session-history traversal / reload
/// (ADR-0082) with the same live modal confirmation
/// flow as Navigate. `target` is the exact URL the
/// renderer peeked and `message` already carries it
/// as `expected_target`, so even the AutoAllow path
/// cannot be retargeted by a history change between
/// peek and dispatch; after a modal approval the
/// live observed snapshot is re-evaluated, so a DOM
/// or layout mutation while the modal was open
/// denies instead of replaying the approval.
pub async fn dispatch_gated_history(
    policy: &mut PolicyEngine,
    action_kind: &'static str,
    target: Option<String>,
    message: ShellToRenderer,
    latest_snapshot_rx: &watch::Receiver<ObservedSnapshot>,
    modal_tx: &mpsc::Sender<ModalPrompt>,
    ipc_send: impl FnOnce(ShellToRenderer),
) -> Result<(), DispatchError> {
    let initial_decision = {
        let observed = latest_snapshot_rx.borrow();
        policy.evaluate_history_traversal(action_kind, target.as_deref(), &observed)
    };
    audit_decision(
        policy,
        &initial_decision,
        action_kind,
        DecisionStage::BeforeModal,
    );
    match initial_decision {
        PolicyDecision::AutoAllow => {
            ipc_send(message);
            Ok(())
        }
        PolicyDecision::HardDeny(v) => Err(DispatchError::Denied(v)),
        PolicyDecision::RequireConfirmation(req) => {
            let approval_key = req.approval_key.clone();
            confirm(policy, modal_tx, req, action_kind).await?;
            policy.record_user_approval(approval_key);
            let live_decision = {
                let observed = latest_snapshot_rx.borrow();
                policy.evaluate_history_traversal(action_kind, target.as_deref(), &observed)
            };
            audit_decision(
                policy,
                &live_decision,
                action_kind,
                DecisionStage::AfterApproval,
            );
            match live_decision {
                PolicyDecision::AutoAllow => {
                    ipc_send(message);
                    Ok(())
                }
                PolicyDecision::HardDeny(v) => Err(DispatchError::Denied(v)),
                PolicyDecision::RequireConfirmation(_) => Err(DispatchError::UserRejected),
            }
        }
    }
}

/// Evaluates a page-initiated history traversal
/// (ADR-0091: JS `history.back()` / `forward()`)
/// with the same destination gate as agent traversal
/// — distinct `action_kind` (`page_go_back` /
/// `page_go_forward`) for budget/approval attribution,
/// evaluation otherwise unchanged — but a
/// `RequireConfirmation` outcome DENIES: page JS can
/// never summon a confirmation modal, so there is no
/// modal channel here at all. The caller has already
/// peeked the target and refused cross-document
/// entries; `message` carries the peeked target as
/// `expected_target` + `expected_same_document`, so
/// the AutoAllow path cannot be retargeted either.
pub fn dispatch_page_history(
    policy: &mut PolicyEngine,
    action_kind: &'static str,
    target: Option<String>,
    message: ShellToRenderer,
    latest_snapshot_rx: &watch::Receiver<ObservedSnapshot>,
    ipc_send: impl FnOnce(ShellToRenderer),
) -> Result<(), DispatchError> {
    let decision = {
        let observed = latest_snapshot_rx.borrow();
        policy.evaluate_history_traversal(action_kind, target.as_deref(), &observed)
    };
    audit_decision(policy, &decision, action_kind, DecisionStage::NoModal);
    match decision {
        PolicyDecision::AutoAllow => {
            ipc_send(message);
            Ok(())
        }
        PolicyDecision::HardDeny(v) => Err(DispatchError::Denied(v)),
        // Page-initiated: confirmation required means
        // deny, silently — no modal, no fetch.
        PolicyDecision::RequireConfirmation(_) => Err(DispatchError::UserRejected),
    }
}

/// Evaluate and send the same bound page-navigation payload. There is no
/// modal channel and no approval replay path.
pub fn dispatch_page_navigation(
    policy: &mut PolicyEngine,
    message: ShellToRenderer,
    latest_snapshot_rx: &watch::Receiver<ObservedSnapshot>,
    ipc_send: impl FnOnce(ShellToRenderer),
) -> Result<(), DispatchError> {
    let ShellToRenderer::PageNavigate {
        ref url,
        kind,
        expected_epoch,
        expected_layout_epoch,
        ..
    } = message
    else {
        return Err(PolicyViolation::InvalidPageNavigationUrl.into());
    };
    let decision = policy.evaluate_page_navigation(
        kind,
        url,
        SnapshotEpochs {
            dom: expected_epoch,
            layout: expected_layout_epoch,
        },
        &latest_snapshot_rx.borrow(),
    );
    audit_decision(
        policy,
        &decision,
        kind.action_kind(),
        DecisionStage::NoModal,
    );
    match decision {
        PolicyDecision::AutoAllow => {
            ipc_send(message);
            Ok(())
        }
        PolicyDecision::HardDeny(v) => Err(DispatchError::Denied(v)),
        PolicyDecision::RequireConfirmation(_) => Err(DispatchError::PageConfirmationRequired),
    }
}

/// Evaluates a `CaptureFramePng` against the live snapshot
/// (same zero-TOCTOU pattern as actions): policy must allow
/// it at dispatch time or the IPC message is never sent.
pub fn dispatch_gated_capture(
    policy: &mut PolicyEngine,
    expected_epoch: DomEpoch,
    viewport_width: u32,
    viewport_height: u32,
    scale: f32,
    latest_snapshot_rx: &watch::Receiver<SemanticSnapshot>,
    ipc_send: impl FnOnce(ShellToRenderer),
) -> Result<(), DispatchError> {
    let decision = {
        let snap = latest_snapshot_rx.borrow();
        policy.evaluate_capture(
            expected_epoch,
            &snap,
            viewport_width,
            viewport_height,
            scale,
        )
    };
    audit_decision(policy, &decision, "capture", DecisionStage::NoModal);
    match decision {
        PolicyDecision::AutoAllow => {
            ipc_send(ShellToRenderer::CaptureFramePng {
                expected_epoch,
                expected_layout_epoch: LayoutPaintEpoch(0),
                viewport_width,
                viewport_height,
                scale,
            });
            Ok(())
        }
        PolicyDecision::HardDeny(violation) => Err(DispatchError::Denied(violation)),
        // Capture never requires confirmation today; treat a
        // future confirmation requirement as a denial rather
        // than sending ungated.
        PolicyDecision::RequireConfirmation(_) => Err(DispatchError::UserRejected),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::{AuditRecord, ConfirmationApprover};
    use crate::policy::SessionPolicy;
    use crate::tab_client::invalidate_observed;
    use ipc_proto::messages::MouseButton;
    use ipc_proto::types::{
        AgentNodeId, Rect, SemanticNode, SemanticRole, TaintedText, VisibilityState,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn observed(layout: u64) -> ObservedSnapshot {
        ObservedSnapshot {
            content_valid: true,
            readonly_nodes: Vec::new(),
            form_actions: Vec::new(),
            form_post_bodies: Vec::new(),
            form_post_field_lens: Vec::new(),
            link_destinations: Vec::new(),
            layout_epoch: LayoutPaintEpoch(layout),
            snapshot: SemanticSnapshot {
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
                nodes: vec![SemanticNode {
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
                    visibility: VisibilityState::PartiallyOccluded,
                    interactive: true,
                    disabled: false,
                    focused: false,
                    checked: None,
                    actionable: true,
                    occluded_by: Some(AgentNodeId(2)),
                }],
                has_opaque_canvas_or_webgl: false,
            },
        }
    }

    fn click() -> AgentAction {
        AgentAction::Click {
            node_id: AgentNodeId(1),
            button: MouseButton::Left,
        }
    }

    #[tokio::test]
    async fn click_auto_allow_and_hard_deny_are_attributed_to_policy() {
        let mut snapshot = observed(5);
        snapshot.snapshot.nodes[0].visibility = VisibilityState::Visible;
        snapshot.snapshot.nodes[0].occluded_by = None;
        let expected = snapshot.epochs();
        let (_snap_tx, snap_rx) = watch::channel(snapshot);
        let (modal_tx, mut modal_rx) = mpsc::channel(1);
        let mut policy = PolicyEngine::new(SessionPolicy::default());
        let mut sent = None;
        dispatch_gated_action_epochs(&mut policy, expected, click(), &snap_rx, &modal_tx, |msg| {
            sent = Some(msg)
        })
        .await
        .unwrap();
        assert!(matches!(sent, Some(ShellToRenderer::PerformAction { .. })));
        let stale = SnapshotEpochs {
            dom: DomEpoch(0),
            ..expected
        };
        assert!(matches!(
            dispatch_gated_action_epochs(
                &mut policy,
                stale,
                click(),
                &snap_rx,
                &modal_tx,
                |_| panic!("denied click dispatched")
            )
            .await,
            Err(DispatchError::Denied(
                PolicyViolation::StaleSnapshotEpoch { .. }
            ))
        ));
        assert!(matches!(
            modal_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(
            policy.audit_log().records(),
            [
                AuditRecord {
                    seq: 1,
                    source: ApprovalSource::AgentAutoAllow,
                    outcome: AuditOutcome::AutoAllowed,
                    action_kind: "click"
                },
                AuditRecord {
                    seq: 2,
                    source: ApprovalSource::PolicyHardDeny,
                    outcome: AuditOutcome::Denied,
                    action_kind: "click"
                },
            ]
        );
    }

    async fn check_modal_attribution(
        approver: Option<ConfirmationApprover>,
        answer: Option<bool>,
        source: ApprovalSource,
        outcome: AuditOutcome,
    ) {
        let snapshot = observed(5);
        let expected = snapshot.epochs();
        let (_snap_tx, snap_rx) = watch::channel(snapshot);
        let (modal_tx, mut modal_rx) = mpsc::channel::<ModalPrompt>(1);
        let mut policy = PolicyEngine::new(SessionPolicy::default());
        let audit = policy.audit_log();
        if let Some(approver) = approver {
            policy.set_audit_context(audit.clone(), approver);
        }
        let mut sent = None;
        let (result, ()) = tokio::join!(
            async {
                let modal_tx = modal_tx;
                dispatch_gated_action_epochs(
                    &mut policy,
                    expected,
                    click(),
                    &snap_rx,
                    &modal_tx,
                    |msg| sent = Some(msg),
                )
                .await
            },
            async {
                let prompt = modal_rx.recv().await.expect("confirmation modal");
                assert!(audit.is_empty());
                if let Some(answer) = answer {
                    prompt.responder.send(answer).unwrap();
                }
            }
        );
        match answer {
            Some(true) => assert!(result.is_ok()),
            Some(false) => assert!(matches!(result, Err(DispatchError::UserRejected))),
            None => assert!(matches!(result, Err(DispatchError::UiUnavailable))),
        }
        assert_eq!(sent.is_some(), answer == Some(true));
        assert_eq!(
            audit.records(),
            [AuditRecord {
                seq: 1,
                source,
                outcome,
                action_kind: "click"
            }]
        );
    }

    #[tokio::test]
    async fn modal_approval_defaults_to_non_human_harness() {
        check_modal_attribution(
            None,
            Some(true),
            ApprovalSource::HarnessConfirmation,
            AuditOutcome::Approved,
        )
        .await;
    }

    #[tokio::test]
    async fn modal_approval_from_human_owner_is_marked_human() {
        check_modal_attribution(
            Some(ConfirmationApprover::Human),
            Some(true),
            ApprovalSource::HumanConfirmation,
            AuditOutcome::Approved,
        )
        .await;
    }

    #[tokio::test]
    async fn modal_rejection_from_human_owner_is_marked_human() {
        check_modal_attribution(
            Some(ConfirmationApprover::Human),
            Some(false),
            ApprovalSource::HumanConfirmation,
            AuditOutcome::Rejected,
        )
        .await;
    }

    #[tokio::test]
    async fn unavailable_modal_records_denial_not_approval() {
        // Even with a Human owner configured, no answer means
        // no human voice may be recorded (Dot #159 P2-01).
        check_modal_attribution(
            Some(ConfirmationApprover::Human),
            None,
            ApprovalSource::ChannelUnavailable,
            AuditOutcome::Denied,
        )
        .await;
    }

    #[tokio::test]
    async fn modal_human_scroll_invalidates_pending_confirmation() {
        // Dot P3-01: a human scroll while the confirmation
        // modal is open advances the layout epoch and
        // invalidates the content; approving afterwards must
        // deny and never send IPC.
        let (snap_tx, snap_rx) = watch::channel(observed(5));
        let (modal_tx, mut modal_rx) = mpsc::channel(1);
        let sent = Arc::new(AtomicBool::new(false));
        let sent_flag = Arc::clone(&sent);
        let mut policy = PolicyEngine::new(SessionPolicy::default());
        let audit = policy.audit_log();
        let dispatch = tokio::spawn(async move {
            dispatch_gated_action_epochs(
                &mut policy,
                SnapshotEpochs {
                    dom: DomEpoch(1),
                    layout: LayoutPaintEpoch(5),
                },
                AgentAction::Click {
                    node_id: AgentNodeId(1),
                    button: MouseButton::Left,
                },
                &snap_rx,
                &modal_tx,
                move |_msg| sent_flag.store(true, Ordering::SeqCst),
            )
            .await
        });
        let prompt = modal_rx.recv().await.expect("confirmation modal");
        invalidate_observed(&snap_tx, DomEpoch(1), LayoutPaintEpoch(6), None);
        prompt.responder.send(true).expect("approve modal");
        let result = dispatch.await.expect("dispatch task");
        assert!(
            matches!(result, Err(DispatchError::Denied(_))),
            "scroll during modal must deny, got {result:?}"
        );
        assert!(!sent.load(Ordering::SeqCst), "IPC must never be sent");
        assert_eq!(
            audit.records(),
            [
                AuditRecord {
                    seq: 1,
                    source: ApprovalSource::HarnessConfirmation,
                    outcome: AuditOutcome::Approved,
                    action_kind: "click"
                },
                AuditRecord {
                    seq: 2,
                    source: ApprovalSource::PolicyHardDeny,
                    outcome: AuditOutcome::Denied,
                    action_kind: "click"
                },
            ]
        );
    }

    #[test]
    fn page_history_confirmation_required_denies_without_ipc() {
        // ADR-0091: page JS can never summon a modal.
        // dispatch_page_history has no modal channel at
        // all; a cross-origin target (RequireConfirmation
        // in policy) denies and sends no IPC, while a
        // same-origin target auto-allows and sends.
        use ipc_proto::messages::NavigationGate;
        let (_snap_tx, snap_rx) = watch::channel(observed(5));
        let sent = Arc::new(AtomicBool::new(false));
        let sent_flag = Arc::clone(&sent);
        let mut policy = PolicyEngine::new(SessionPolicy::default());
        let result = dispatch_page_history(
            &mut policy,
            "page_go_back",
            Some("https://other.test/page1".to_string()),
            ShellToRenderer::GoBack {
                expected_target: Some("https://other.test/page1".to_string()),
                expected_same_document: true,
                gate: NavigationGate::same_origin_only(),
            },
            &snap_rx,
            move |_msg| sent_flag.store(true, Ordering::SeqCst),
        );
        assert!(
            matches!(result, Err(DispatchError::UserRejected)),
            "confirmation-required page traversal must deny, got {result:?}"
        );
        assert!(!sent.load(Ordering::SeqCst), "IPC must never be sent");
        assert_eq!(
            policy.audit_log().records(),
            [AuditRecord {
                seq: 1,
                source: ApprovalSource::PolicyHardDeny,
                outcome: AuditOutcome::Denied,
                action_kind: "page_go_back",
            }]
        );

        let sent = Arc::new(AtomicBool::new(false));
        let sent_flag = Arc::clone(&sent);
        let mut policy = PolicyEngine::new(SessionPolicy::default());
        let result = dispatch_page_history(
            &mut policy,
            "page_go_back",
            Some("https://example.test/page1".to_string()),
            ShellToRenderer::GoBack {
                expected_target: Some("https://example.test/page1".to_string()),
                expected_same_document: true,
                gate: NavigationGate::same_origin_only(),
            },
            &snap_rx,
            move |_msg| sent_flag.store(true, Ordering::SeqCst),
        );
        assert!(
            result.is_ok(),
            "same-origin page traversal allows: {result:?}"
        );
        assert!(sent.load(Ordering::SeqCst), "IPC must be sent on allow");
    }

    #[test]
    fn page_navigation_policy_and_dispatch_matrix() {
        use ipc_proto::messages::PageNavigationKind;
        use ipc_proto::types::NavigationId;
        let mut live = observed(5);
        live.snapshot.url = "http://127.0.0.1:8/".into();
        let (tx, rx) = watch::channel(live.clone());
        let other = "http://127.0.0.1:9";
        let local = "http://127.0.0.1:8/next";
        for (case, target, allow) in [
            ("local", local, true),
            ("cross", other, false),
            ("allowed", other, true),
            ("blocked", local, false),
            ("restricted", other, false),
            ("invalid", "not a URL", false),
            ("userinfo", "http://user@127.0.0.1:8/", false),
            ("budget", local, false),
            ("content", local, false),
            ("stale", local, false),
            ("long query", "http://127.0.0.1:9/?q=fictional", false),
        ] {
            let mut session = SessionPolicy::default();
            let mut snapshot = live.clone();
            let mut layout = snapshot.layout_epoch;
            match case {
                "allowed" => {
                    session.allowed_origins.insert(other.into());
                }
                "blocked" => {
                    session.blocked_origins.insert("http://127.0.0.1:8".into());
                }
                "restricted" => session.restricted_origin = Some("http://127.0.0.1:8".into()),
                "budget" => session.max_actions_per_turn = 0,
                "content" => snapshot.content_valid = false,
                "stale" => layout = LayoutPaintEpoch(4),
                "long query" => session.max_unconfirmed_query_len = 1,
                _ => {}
            }
            tx.send(snapshot).unwrap();
            let mut policy = PolicyEngine::new(session);
            let mut sent = false;
            let kind = if case == "local" {
                PageNavigationKind::Assign
            } else {
                PageNavigationKind::Href
            };
            let payload = ShellToRenderer::PageNavigate {
                url: target.into(),
                kind,
                expected_navigation: NavigationId(1),
                expected_epoch: live.snapshot.epoch,
                expected_layout_epoch: layout,
                gate: policy.navigation_gate(Some(&live.snapshot.url)),
            };
            let result = dispatch_page_navigation(&mut policy, payload, &rx, |_| sent = true);
            assert_eq!(result.is_ok(), allow, "{case}: {result:?}");
            assert_eq!(sent, allow, "{case}");
            if matches!(case, "cross" | "long query") {
                assert!(matches!(
                    result,
                    Err(DispatchError::PageConfirmationRequired)
                ));
            }
            assert_eq!(
                policy.audit_log().records(),
                [AuditRecord {
                    seq: 1,
                    source: if allow {
                        ApprovalSource::AgentAutoAllow
                    } else {
                        ApprovalSource::PolicyHardDeny
                    },
                    outcome: if allow {
                        AuditOutcome::AutoAllowed
                    } else {
                        AuditOutcome::Denied
                    },
                    action_kind: kind.action_kind(),
                }],
                "{case}"
            );
        }
    }
}
