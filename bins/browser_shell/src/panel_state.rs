use ai_bridge::audit::HumanInputContext;
use ai_bridge::dispatch::ModalPrompt;
use ai_bridge::policy::RiskReason;
use ai_bridge::subagent::{HandoffState, SubagentArtifact, SubagentProgressEvent, SubagentStatus};
use ipc_proto::types::{DomEpoch, TabId};
use std::collections::VecDeque;
use std::time::Instant;
use tokio::sync::watch;

pub enum PanelPhase {
    Idle,
    StartupFailed {
        reason: String,
    },
    Running {
        task_id: String,
        goal: String,
        current_step: u32,
        vision_active: bool,
    },
    WaitingForApproval {
        task_id: String,
        goal: String,
        current_step: u32,
        pending_modal: PendingApprovalModal,
    },
    UserTakenOver {
        task_id: String,
        goal: String,
        reason: String,
        since: Instant,
    },
    Finished {
        status: SubagentStatus,
        artifact: Option<SubagentArtifact>,
    },
}

pub struct PendingApprovalModal {
    pub prompt: ModalPrompt,
    pub opened_at: Instant,
    pub epoch_invalidated: bool,
    pub latest_observed_epoch: DomEpoch,
}

#[derive(Debug, Clone)]
pub struct ProgressCard {
    pub badge: CardBadge,
    pub title: String,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardBadge {
    Step,
    Vision,
    Approval,
    Takeover,
    Done,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelUiAction {
    TakeOver,
    Resume,
    CancelTask,
    ApproveModal,
    RejectModal,
    DismissFinished,
    StartTask {
        goal: String,
        start_url: Option<String>,
    },
}

pub struct TabSidePanelState {
    pub tab_id: TabId,
    pub phase: PanelPhase,
    pub cards: VecDeque<ProgressCard>,
    pub latest_epoch: DomEpoch,
    /// Live task-prompt inputs, edited in the side panel while Idle/Finished.
    pub goal_input: String,
    pub url_input: String,
    handoff_tx: Option<watch::Sender<HandoffState>>,
}

impl TabSidePanelState {
    pub fn new(tab_id: TabId) -> Self {
        Self {
            tab_id,
            phase: PanelPhase::Idle,
            cards: VecDeque::with_capacity(64),
            latest_epoch: DomEpoch(0),
            goal_input: String::new(),
            url_input: String::new(),
            handoff_tx: None,
        }
    }

    pub fn attach_handoff_channel(&mut self, tx: watch::Sender<HandoffState>) {
        self.handoff_tx = Some(tx);
    }

    /// Audit context for viewport input received in this phase:
    /// takeover only while a handoff is actually in effect;
    /// Idle/Finished browsing is ordinary GUI input (P2-02).
    pub fn human_input_context(&self) -> HumanInputContext {
        if matches!(self.phase, PanelPhase::UserTakenOver { .. }) {
            HumanInputContext::Takeover
        } else {
            HumanInputContext::Gui
        }
    }

    pub fn allows_human_viewport_input(&self) -> bool {
        matches!(
            self.phase,
            PanelPhase::Idle | PanelPhase::UserTakenOver { .. } | PanelPhase::Finished { .. }
        )
    }

    pub fn shows_agent_control_ring(&self) -> bool {
        matches!(
            self.phase,
            PanelPhase::Running { .. } | PanelPhase::WaitingForApproval { .. }
        )
    }

    pub fn on_startup_failed(&mut self, reason: String) {
        self.phase = PanelPhase::StartupFailed { reason };
    }

    pub fn on_dom_epoch_advanced(&mut self, new_epoch: DomEpoch) {
        self.latest_epoch = new_epoch;
        if let PanelPhase::WaitingForApproval { pending_modal, .. } = &mut self.phase {
            pending_modal.latest_observed_epoch = new_epoch;
            if pending_modal.prompt.request.approval_key.epoch != new_epoch {
                pending_modal.epoch_invalidated = true;
            }
        }
    }

    pub fn on_progress_event(&mut self, event: SubagentProgressEvent) {
        match event {
            SubagentProgressEvent::Started { task_id, goal, .. } => {
                self.cards.clear();
                self.push_card(CardBadge::Step, "Task started", goal.clone());
                self.phase = PanelPhase::Running {
                    task_id,
                    goal,
                    current_step: 0,
                    vision_active: false,
                };
            }
            SubagentProgressEvent::StepStarted {
                step,
                tier,
                summary,
            } => {
                self.push_card(CardBadge::Step, format!("Step {step} ({tier:?})"), summary);
                if let PanelPhase::Running {
                    current_step,
                    vision_active,
                    ..
                } = &mut self.phase
                {
                    *current_step = step;
                    *vision_active = matches!(tier, ai_bridge::provider::ModelTier::Vision);
                }
            }
            SubagentProgressEvent::VisionEscalation { step, reason } => {
                self.push_card(
                    CardBadge::Vision,
                    format!("Set-of-Mark vision check • Step {step}"),
                    reason,
                );
                if let PanelPhase::Running { vision_active, .. } = &mut self.phase {
                    *vision_active = true;
                }
            }
            SubagentProgressEvent::WaitingForUserApproval {
                step,
                action_summary,
            } => {
                self.push_card(
                    CardBadge::Approval,
                    format!("Awaiting confirmation • Step {step}"),
                    action_summary,
                );
            }
            SubagentProgressEvent::PausedForHumanTakeover { reason } => {
                self.push_card(CardBadge::Takeover, "Human takeover active", reason.clone());
                if let PanelPhase::Running { task_id, goal, .. } = &self.phase {
                    self.phase = PanelPhase::UserTakenOver {
                        task_id: task_id.clone(),
                        goal: goal.clone(),
                        reason,
                        since: Instant::now(),
                    };
                }
            }
            SubagentProgressEvent::ResumedFromHumanTakeover { new_epoch } => {
                self.latest_epoch = new_epoch;
                self.push_card(
                    CardBadge::Step,
                    "Resumed agent",
                    format!("Synced to fresh DOM epoch {}", new_epoch.0),
                );
                if let PanelPhase::UserTakenOver { task_id, goal, .. } = &self.phase {
                    self.phase = PanelPhase::Running {
                        task_id: task_id.clone(),
                        goal: goal.clone(),
                        current_step: 0,
                        vision_active: false,
                    };
                }
            }
            SubagentProgressEvent::Completed { status } => {
                let badge = match status {
                    SubagentStatus::Succeeded => CardBadge::Done,
                    _ => CardBadge::Error,
                };
                self.push_card(badge, format!("Finished: {status:?}"), String::new());
                self.phase = PanelPhase::Finished {
                    status,
                    artifact: None,
                };
                self.handoff_tx = None;
            }
        }
    }

    /// Store the final artifact when the background subagent task returns
    /// (ShellWakeEvent::SubagentCompleted). The Completed progress event
    /// already moved the panel to Finished; this fills in the artifact so
    /// the panel can show the result summary.
    pub fn on_subagent_completed(&mut self, artifact: SubagentArtifact) {
        let status = artifact.status;
        self.push_card(
            match status {
                SubagentStatus::Succeeded => CardBadge::Done,
                _ => CardBadge::Error,
            },
            format!("Result: {status:?}"),
            artifact.summary.clone(),
        );
        self.phase = PanelPhase::Finished {
            status,
            artifact: Some(artifact),
        };
        self.handoff_tx = None;
    }

    pub fn on_modal_prompt(&mut self, prompt: ModalPrompt) {
        let stale = prompt.request.approval_key.epoch != self.latest_epoch;
        let (task_id, goal, current_step) = match &self.phase {
            PanelPhase::Running {
                task_id,
                goal,
                current_step,
                ..
            } => (task_id.clone(), goal.clone(), *current_step),
            _ => ("ad-hoc".into(), "Interactive action".into(), 0),
        };

        self.phase = PanelPhase::WaitingForApproval {
            task_id,
            goal,
            current_step,
            pending_modal: PendingApprovalModal {
                prompt,
                opened_at: Instant::now(),
                epoch_invalidated: stale,
                latest_observed_epoch: self.latest_epoch,
            },
        };
    }

    pub fn handle_ui_action(&mut self, action: PanelUiAction) {
        match action {
            PanelUiAction::TakeOver => {
                if let Some(tx) = &self.handoff_tx {
                    let _ = tx.send(HandoffState::UserTakenOver);
                }
                if let PanelPhase::Running { task_id, goal, .. } = &self.phase {
                    self.phase = PanelPhase::UserTakenOver {
                        task_id: task_id.clone(),
                        goal: goal.clone(),
                        reason: "Paused by user".into(),
                        since: Instant::now(),
                    };
                }
            }
            PanelUiAction::Resume => {
                if let Some(tx) = &self.handoff_tx {
                    let _ = tx.send(HandoffState::Running);
                }
            }
            PanelUiAction::CancelTask => {
                self.resolve_modal(false);
                if let Some(tx) = &self.handoff_tx {
                    let _ = tx.send(HandoffState::Cancelled);
                }
            }
            PanelUiAction::ApproveModal => self.resolve_modal(true),
            PanelUiAction::RejectModal => self.resolve_modal(false),
            PanelUiAction::DismissFinished => {
                self.phase = PanelPhase::Idle;
                self.cards.clear();
            }
            PanelUiAction::StartTask { .. } => {
                if matches!(self.phase, PanelPhase::StartupFailed { .. }) {
                    return;
                }
                // The goal/URL travel with the action to BrowserShellApp,
                // which hands them to the background Tokio bridge. The panel
                // itself only clears the inputs; the phase moves to Running
                // when the subagent's Started progress event arrives.
                self.goal_input.clear();
                self.url_input.clear();
            }
        }
    }

    fn resolve_modal(&mut self, approved: bool) {
        let prev = std::mem::replace(&mut self.phase, PanelPhase::Idle);
        match prev {
            PanelPhase::WaitingForApproval {
                task_id,
                goal,
                current_step,
                pending_modal,
            } => {
                // Stale approval: drop the responder without a
                // vote. Sending false would audit as a human
                // rejection the user never made (Dot #159 P2-01);
                // channel-closed audits ChannelUnavailable/Denied.
                let stale_approval = approved && pending_modal.epoch_invalidated;
                let final_vote = approved && !pending_modal.epoch_invalidated;
                if !stale_approval {
                    let _ = pending_modal.prompt.responder.send(final_vote);
                }

                self.push_card(
                    if final_vote {
                        CardBadge::Done
                    } else {
                        CardBadge::Error
                    },
                    if stale_approval {
                        "Approval stale — action not sent"
                    } else if final_vote {
                        "Action approved"
                    } else {
                        "Action rejected"
                    },
                    pending_modal.prompt.request.summary,
                );
                self.phase = PanelPhase::Running {
                    task_id,
                    goal,
                    current_step,
                    vision_active: false,
                };
            }
            other => self.phase = other,
        }
    }

    fn push_card(&mut self, badge: CardBadge, title: impl Into<String>, detail: impl Into<String>) {
        if self.cards.len() == 64 {
            self.cards.pop_front();
        }
        self.cards.push_back(ProgressCard {
            badge,
            title: title.into(),
            detail: detail.into(),
        });
    }
}

pub fn format_risk_reason(reason: &RiskReason) -> String {
    match reason {
        RiskReason::HighImpactButtonLabel(kw) => {
            format!("High-impact button label matches \"{kw}\"")
        }
        RiskReason::FormSubmission => "Submits form data".into(),
        RiskReason::CrossOriginNavigation {
            from_origin,
            to_origin,
        } => {
            format!("Leaves origin {from_origin} -> {to_origin}")
        }
        RiskReason::SuspectedUrlExfiltration { query_len } => {
            format!("Long cross-origin query payload ({query_len} bytes)")
        }
        RiskReason::SuspectedFormDataExfiltration { body_len } => {
            format!("Large cross-origin form POST body ({body_len} bytes)")
        }
        RiskReason::SensitiveTextPayload => {
            "Typed text resembles a payment card or API secret".into()
        }
        RiskReason::OpaqueCanvasInteraction => {
            "Click targets an opaque canvas/WebGL surface".into()
        }
        RiskReason::PartiallyOccludedTarget => {
            "Target control is partially covered by another element".into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ai_bridge::policy::{ApprovalKey, ApprovalRequest};
    use ai_bridge::provider::ModelTier;
    use ipc_proto::types::{AgentNodeId, LayoutPaintEpoch};
    use tokio::sync::oneshot;

    fn started_panel() -> TabSidePanelState {
        let mut panel = TabSidePanelState::new(TabId(1));
        panel.on_progress_event(SubagentProgressEvent::Started {
            task_id: "t1".to_string(),
            tab_id: TabId(1),
            goal: "Click Continue".to_string(),
        });
        panel
    }

    /// A confirmation modal bound to `epoch`, with its responder receiver
    /// returned so the test can assert the vote without an async runtime.
    fn modal_prompt(epoch: DomEpoch) -> (ModalPrompt, oneshot::Receiver<bool>) {
        let (tx, rx) = oneshot::channel();
        let prompt = ModalPrompt {
            request: ApprovalRequest {
                approval_key: ApprovalKey {
                    epoch,
                    layout_epoch: LayoutPaintEpoch(1),
                    target_node: Some(AgentNodeId(2)),
                    action_kind: "click",
                },
                summary: "Checkout".to_string(),
                reasons: vec![],
            },
            responder: tx,
        };
        (prompt, rx)
    }

    fn is_running(panel: &TabSidePanelState) -> bool {
        matches!(panel.phase, PanelPhase::Running { .. })
    }

    fn is_finished_succeeded(panel: &TabSidePanelState) -> bool {
        matches!(
            panel.phase,
            PanelPhase::Finished {
                status: SubagentStatus::Succeeded,
                ..
            }
        )
    }

    #[test]
    fn idle_to_running_to_finished_lifecycle() {
        let mut panel = TabSidePanelState::new(TabId(1));
        assert!(matches!(panel.phase, PanelPhase::Idle));
        assert!(panel.allows_human_viewport_input());
        assert!(!panel.shows_agent_control_ring());

        panel.on_progress_event(SubagentProgressEvent::Started {
            task_id: "t1".to_string(),
            tab_id: TabId(1),
            goal: "Click Continue".to_string(),
        });
        assert!(is_running(&panel));
        assert!(!panel.allows_human_viewport_input());
        assert!(panel.shows_agent_control_ring());

        panel.on_progress_event(SubagentProgressEvent::StepStarted {
            step: 1,
            tier: ModelTier::Fast,
            summary: "Observing epoch 1".to_string(),
        });
        assert!(matches!(
            panel.phase,
            PanelPhase::Running {
                current_step: 1,
                ..
            }
        ));
        assert!(!panel.allows_human_viewport_input());
        assert!(panel.shows_agent_control_ring());

        panel.on_progress_event(SubagentProgressEvent::Completed {
            status: SubagentStatus::Succeeded,
        });
        assert!(is_finished_succeeded(&panel));
        assert_eq!(panel.human_input_context(), HumanInputContext::Gui);
        assert!(panel.allows_human_viewport_input());
        assert!(!panel.shows_agent_control_ring());
    }

    #[test]
    fn startup_failure_blocks_viewport_input_and_preserves_task_draft() {
        let mut panel = TabSidePanelState::new(TabId(1));
        panel.goal_input = "Read the fixture".into();
        panel.url_input = "http://127.0.0.1:41000/".into();
        panel.on_startup_failed("Could not start tab_renderer".into());
        assert!(!panel.allows_human_viewport_input());
        assert!(!panel.shows_agent_control_ring());

        panel.handle_ui_action(PanelUiAction::StartTask {
            goal: panel.goal_input.clone(),
            start_url: Some(panel.url_input.clone()),
        });
        assert!(matches!(
            &panel.phase,
            PanelPhase::StartupFailed { reason } if reason == "Could not start tab_renderer"
        ));
        assert_eq!(panel.goal_input, "Read the fixture");
        assert_eq!(panel.url_input, "http://127.0.0.1:41000/");
    }

    #[test]
    fn takeover_and_resume_handoff_updates_watch_channel() {
        let mut panel = TabSidePanelState::new(TabId(1));
        let (tx, rx) = watch::channel(HandoffState::Running);
        panel.attach_handoff_channel(tx);
        panel.on_progress_event(SubagentProgressEvent::Started {
            task_id: "t1".to_string(),
            tab_id: TabId(1),
            goal: "Click Continue".to_string(),
        });
        assert!(is_running(&panel));

        assert_eq!(panel.human_input_context(), HumanInputContext::Gui);
        panel.handle_ui_action(PanelUiAction::TakeOver);
        assert_eq!(panel.human_input_context(), HumanInputContext::Takeover);
        assert_eq!(*rx.borrow(), HandoffState::UserTakenOver);
        assert!(matches!(panel.phase, PanelPhase::UserTakenOver { .. }));
        assert!(panel.allows_human_viewport_input());
        assert!(!panel.shows_agent_control_ring());

        panel.handle_ui_action(PanelUiAction::Resume);
        assert_eq!(*rx.borrow(), HandoffState::Running);
    }

    #[test]
    fn dom_epoch_advance_invalidates_open_modal_and_forces_reject() {
        let mut panel = started_panel();
        panel.on_dom_epoch_advanced(DomEpoch(5));
        let (prompt, mut modal_rx) = modal_prompt(DomEpoch(5));
        panel.on_modal_prompt(prompt);
        let PanelPhase::WaitingForApproval {
            ref pending_modal, ..
        } = panel.phase
        else {
            panic!("expected WaitingForApproval after modal prompt");
        };
        assert!(!pending_modal.epoch_invalidated);
        assert!(panel.shows_agent_control_ring());

        panel.on_dom_epoch_advanced(DomEpoch(6));
        let PanelPhase::WaitingForApproval {
            ref pending_modal, ..
        } = panel.phase
        else {
            panic!("expected WaitingForApproval after epoch advance");
        };
        assert!(pending_modal.epoch_invalidated);

        // UI-level TOCTOU guard: stale approval sends no vote
        // at all (channel closes), never a false human rejection.
        panel.handle_ui_action(PanelUiAction::ApproveModal);
        assert_eq!(
            modal_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed),
            "stale modal approval must drop the responder"
        );
        assert!(is_running(&panel));
    }

    #[test]
    fn cancel_task_rejects_open_modal_and_signals_cancelled() {
        let mut panel = started_panel();
        let (tx, rx) = watch::channel(HandoffState::Running);
        panel.attach_handoff_channel(tx);
        panel.on_dom_epoch_advanced(DomEpoch(5));
        let (prompt, mut modal_rx) = modal_prompt(DomEpoch(5));
        panel.on_modal_prompt(prompt);
        assert!(matches!(panel.phase, PanelPhase::WaitingForApproval { .. }));

        panel.handle_ui_action(PanelUiAction::CancelTask);
        assert_eq!(
            modal_rx.try_recv(),
            Ok(false),
            "cancel must reject the open modal without hanging"
        );
        assert_eq!(*rx.borrow(), HandoffState::Cancelled);
    }
}
