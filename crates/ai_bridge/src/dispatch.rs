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
            ipc_send(ShellToRenderer::Navigate { url });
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
                    ipc_send(ShellToRenderer::Navigate { url });
                    Ok(())
                }
                PolicyDecision::HardDeny(v) => Err(DispatchError::Denied(v)),
                PolicyDecision::RequireConfirmation(_) => Err(DispatchError::UserRejected),
            }
        }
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
