use ipc_proto::messages::{AgentAction, ShellToRenderer};
use ipc_proto::types::{
    DomEpoch, LayoutPaintEpoch, ObservedSnapshot, SemanticSnapshot, SnapshotEpochs,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::policy::{ApprovalRequest, PolicyDecision, PolicyEngine, PolicyViolation};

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
            let (tx, rx) = oneshot::channel();
            modal_tx
                .send(ModalPrompt {
                    request: req,
                    responder: tx,
                })
                .await
                .map_err(|_| DispatchError::UiUnavailable)?;

            let approved = rx.await.map_err(|_| DispatchError::UiUnavailable)?;
            if !approved {
                return Err(DispatchError::UserRejected);
            }

            // Re-borrow the live snapshot AFTER user confirmation to defeat TOCTOU swaps.
            policy.record_user_approval(approval_key);
            let live_decision = {
                let live_snap = latest_snapshot_rx.borrow();
                policy.evaluate_action(expected_epoch, &action, &live_snap)
            };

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
            let (tx, rx) = oneshot::channel();
            modal_tx
                .send(ModalPrompt {
                    request: req,
                    responder: tx,
                })
                .await
                .map_err(|_| DispatchError::UiUnavailable)?;

            let approved = rx.await.map_err(|_| DispatchError::UiUnavailable)?;
            if !approved {
                return Err(DispatchError::UserRejected);
            }

            policy.record_user_approval(approval_key);
            let live_decision = {
                let observed = latest_snapshot_rx.borrow();
                policy.evaluate_action_epochs(expected, &action, &observed)
            };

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
            let (tx, rx) = oneshot::channel();
            modal_tx
                .send(ModalPrompt {
                    request: req,
                    responder: tx,
                })
                .await
                .map_err(|_| DispatchError::UiUnavailable)?;

            let approved = rx.await.map_err(|_| DispatchError::UiUnavailable)?;
            if !approved {
                return Err(DispatchError::UserRejected);
            }

            policy.record_user_approval(approval_key);
            let live_decision = {
                let observed = latest_snapshot_rx.borrow();
                policy.evaluate_navigate(&url, Some(&observed.snapshot))
            };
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
    match initial_decision {
        PolicyDecision::AutoAllow => {
            ipc_send(message);
            Ok(())
        }
        PolicyDecision::HardDeny(v) => Err(DispatchError::Denied(v)),
        PolicyDecision::RequireConfirmation(req) => {
            let approval_key = req.approval_key.clone();
            let (tx, rx) = oneshot::channel();
            modal_tx
                .send(ModalPrompt {
                    request: req,
                    responder: tx,
                })
                .await
                .map_err(|_| DispatchError::UiUnavailable)?;
            let approved = rx.await.map_err(|_| DispatchError::UiUnavailable)?;
            if !approved {
                return Err(DispatchError::UserRejected);
            }
            policy.record_user_approval(approval_key);
            let live_decision = {
                let observed = latest_snapshot_rx.borrow();
                policy.evaluate_history_traversal(action_kind, target.as_deref(), &observed)
            };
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
        let dispatch = tokio::spawn(async move {
            let mut policy = PolicyEngine::new(SessionPolicy::default());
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
}
