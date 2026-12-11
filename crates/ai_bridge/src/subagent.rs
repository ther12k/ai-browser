use std::collections::HashSet;
use std::time::{Duration, Instant};
use ipc_proto::messages::{AgentAction, DiffError};
use ipc_proto::types::{DomEpoch, SemanticDiff, SemanticSnapshot, TabId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::framing::NonceFramer;
use crate::policy::{PolicyEngine, SessionPolicy};
use crate::provider::{
    ChatMessage, ContentPart, MessageRole, ModelTier, ReasoningEffort,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProfileIsolation {
    /// Clean ephemeral tab profile: zero access to user cookies or saved logins.
    IsolatedEphemeral,
    /// Uses the active user profile (requires explicit user permission & PolicyEngine gates).
    SharedUserSession,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserSubagentTask {
    pub task_id: String,
    pub goal: String,
    pub start_url: Option<String>,
    pub done_condition: String,
    pub allowed_domains: HashSet<String>,
    pub denied_domains: HashSet<String>,
    pub profile_isolation: ProfileIsolation,
    pub max_steps: u32,
    pub timeout_secs: u64,
    pub record_keyframes: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffState {
    Running,
    UserTakenOver,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SubagentProgressEvent {
    Started { task_id: String, tab_id: TabId, goal: String },
    StepStarted { step: u32, tier: ModelTier, summary: String },
    WaitingForUserApproval { step: u32, action_summary: String },
    PausedForHumanTakeover { reason: String },
    ResumedFromHumanTakeover { new_epoch: DomEpoch },
    VisionEscalation { step: u32, reason: String },
    Completed { status: SubagentStatus },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubagentStatus {
    Succeeded,
    NeedsHumanIntervention,
    BudgetExhausted,
    Cancelled,
    PolicyBlocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionTraceEntry {
    pub step: u32,
    pub epoch_before: DomEpoch,
    pub epoch_after: DomEpoch,
    pub tool_name: String,
    pub outcome_summary: String,
    pub keyframe_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentArtifact {
    pub task_id: String,
    pub status: SubagentStatus,
    pub final_url: String,
    pub extracted_result: Value,
    pub summary: String,
    pub trace: Vec<ActionTraceEntry>,
    pub total_steps: u32,
}

#[async_trait::async_trait]
pub trait SubagentTabHandle: Send + Sync {
    fn tab_id(&self) -> TabId;
    async fn snapshot(&self, viewport_only: bool) -> Result<SemanticSnapshot, String>;
    async fn capture_som_png_base64(&self) -> Result<String, String>;
    async fn diff_since(&self, since_epoch: DomEpoch) -> Result<Result<SemanticDiff, DiffError>, String>;
    async fn navigate(&self, policy: &mut PolicyEngine, url: &str) -> Result<SemanticSnapshot, String>;
    async fn execute_gated_action(
        &self,
        policy: &mut PolicyEngine,
        expected_epoch: DomEpoch,
        action: AgentAction,
    ) -> Result<SemanticSnapshot, String>;
}

pub struct BrowserSubagent {
    task: BrowserSubagentTask,
    policy: PolicyEngine,
    framer: NonceFramer,
    handoff_rx: watch::Receiver<HandoffState>,
    progress_tx: mpsc::Sender<SubagentProgressEvent>,
}

impl BrowserSubagent {
    pub fn spawn_new(
        task: BrowserSubagentTask,
        base_policy: SessionPolicy,
        handoff_rx: watch::Receiver<HandoffState>,
        progress_tx: mpsc::Sender<SubagentProgressEvent>,
    ) -> Self {
        let mut scoped = base_policy;
        scoped.max_actions_per_turn = task.max_steps;
        scoped.blocked_origins.extend(task.denied_domains.iter().cloned());
        for origin in &task.allowed_domains {
            if !scoped.blocked_origins.contains(origin) {
                scoped.allowed_origins.insert(origin.clone());
            }
        }

        Self {
            task,
            policy: PolicyEngine::new(scoped),
            framer: NonceFramer::new_for_turn(16_384),
            handoff_rx,
            progress_tx,
        }
    }

    pub async fn run(
        &mut self,
        tab: &dyn SubagentTabHandle,
        router: &crate::router::ModelRouter,
    ) -> SubagentArtifact {
        let deadline = Instant::now() + Duration::from_secs(self.task.timeout_secs);
        let mut trace = Vec::new();
        let mut unchanged_epoch_streak: u8 = 0;
        let mut force_vision_next_step = false;
        // Epoch + URL of the last observation framed for the LLM, so a
        // later step on the same URL can observe a compact SemanticDiff
        // instead of a full snapshot.
        let mut last_observed: Option<(DomEpoch, String)> = None;

        let _ = self
            .progress_tx
            .send(SubagentProgressEvent::Started {
                task_id: self.task.task_id.clone(),
                tab_id: tab.tab_id(),
                goal: self.task.goal.clone(),
            })
            .await;

        let mut history = vec![ChatMessage {
            role: MessageRole::System,
            parts: vec![ContentPart::Text(format!(
                "You are an isolated Browser Subagent executing a single bounded task.\n\
                 Goal: {}\n\
                 Done condition: {}\n\
                 Call `finish_task` as soon as the done condition is verified. \
                 Call `request_human_takeover` for logins, 2FA, CAPTCHAs, or checkout.\n{}",
                self.task.goal,
                self.task.done_condition,
                self.framer.system_boundary_instruction()
            ))],
            cache_breakpoint: true,
        }];

        let mut current_snap = match &self.task.start_url {
            Some(url) => match tab.navigate(&mut self.policy, url).await {
                Ok(s) => s,
                Err(err) => {
                    return self.finish_artifact(
                        SubagentStatus::PolicyBlocked,
                        url.clone(),
                        Value::Null,
                        format!("Initial navigation blocked or failed: {err}"),
                        trace,
                    );
                }
            },
            None => match tab.snapshot(true).await {
                Ok(s) => s,
                Err(err) => {
                    return self.finish_artifact(
                        SubagentStatus::NeedsHumanIntervention,
                        String::new(),
                        Value::Null,
                        format!("Failed to read active tab: {err}"),
                        trace,
                    );
                }
            },
        };

        for step in 1..=self.task.max_steps {
            if Instant::now() >= deadline {
                return self.finish_artifact(
                    SubagentStatus::BudgetExhausted,
                    current_snap.url,
                    Value::Null,
                    "Subagent time budget exceeded before done condition was met.".into(),
                    trace,
                );
            }

            if let Err(cancelled_status) = self.await_if_user_taken_over(tab, &mut current_snap).await {
                return self.finish_artifact(
                    cancelled_status,
                    current_snap.url,
                    Value::Null,
                    "Task cancelled by user.".into(),
                    trace,
                );
            }

            let needs_vision = force_vision_next_step || current_snap.has_opaque_canvas_or_webgl;
            let tier = if needs_vision {
                ModelTier::Vision
            } else {
                ModelTier::Fast
            };

            let _ = self
                .progress_tx
                .send(SubagentProgressEvent::StepStarted {
                    step,
                    tier,
                    summary: format!(
                        "Observing epoch {} at {}",
                        current_snap.epoch.0, current_snap.url
                    ),
                })
                .await;

            // Delta observation: on the same URL with a changed epoch
            // (and no vision escalation), ask the renderer for the
            // compact diff since the last observed epoch. Any failure —
            // expired ring epoch, transport error, a new URL, or vision
            // — falls back cleanly to a full snapshot.
            let observation = match &last_observed {
                Some((prev_epoch, prev_url))
                    if *prev_url == current_snap.url
                        && *prev_epoch != current_snap.epoch
                        && !needs_vision =>
                {
                    match tab.diff_since(*prev_epoch).await {
                        Ok(Ok(diff)) => self.framer.frame_diff(&diff),
                        _ => self.framer.frame_snapshot(&current_snap),
                    }
                }
                _ => self.framer.frame_snapshot(&current_snap),
            };
            last_observed = Some((current_snap.epoch, current_snap.url.clone()));

            let mut obs_parts = vec![ContentPart::Text(observation)];
            if needs_vision {
                if let Ok(png_b64) = tab.capture_som_png_base64().await {
                    obs_parts.push(ContentPart::ImagePng { base64: png_b64 });
                }
                force_vision_next_step = false;
            }
            history.push(ChatMessage {
                role: MessageRole::User,
                parts: obs_parts,
                cache_breakpoint: false,
            });

            trim_subagent_history(&mut history, 12);

            let resp = match router
                .complete_for_tier(
                    tier,
                    &current_snap.url,
                    history.clone(),
                    crate::tools::subagent_browser_tools(),
                    Some(ReasoningEffort::Low),
                )
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    return self.finish_artifact(
                        SubagentStatus::NeedsHumanIntervention,
                        current_snap.url,
                        Value::Null,
                        format!("Model provider failure on step {step}: {err}"),
                        trace,
                    );
                }
            };

            history.push(ChatMessage {
                role: MessageRole::Assistant,
                parts: resp.parts.clone(),
                cache_breakpoint: false,
            });

            let Some((call_id, tool_name, args)) = first_tool_call(&resp.parts) else {
                return self.finish_artifact(
                    SubagentStatus::NeedsHumanIntervention,
                    current_snap.url,
                    Value::Null,
                    "Subagent stopped without calling finish_task or a browser action.".into(),
                    trace,
                );
            };

            if tool_name == "finish_task" {
                let summary = args["summary"].as_str().unwrap_or("Completed").to_string();
                let extracted = args.get("result").cloned().unwrap_or(Value::Null);
                return self.finish_artifact(
                    SubagentStatus::Succeeded,
                    current_snap.url,
                    extracted,
                    summary,
                    trace,
                );
            }

            if tool_name == "request_human_takeover" {
                let reason = args["reason"]
                    .as_str()
                    .unwrap_or("Manual step required")
                    .to_string();
                let _ = self
                    .progress_tx
                    .send(SubagentProgressEvent::PausedForHumanTakeover {
                        reason: reason.clone(),
                    })
                    .await;
                return self.finish_artifact(
                    SubagentStatus::NeedsHumanIntervention,
                    current_snap.url,
                    Value::Null,
                    reason,
                    trace,
                );
            }

            let epoch_before = current_snap.epoch;
            let exec_result = match crate::tools::parse_agent_action(&tool_name, &args) {
                Ok(action) => {
                    tab.execute_gated_action(&mut self.policy, epoch_before, action)
                        .await
                }
                Err(parse_err) => Err(parse_err),
            };

            let (tool_msg, is_error) = match exec_result {
                Ok(next_snap) => {
                    let epoch_after = next_snap.epoch;
                    if epoch_after == epoch_before {
                        unchanged_epoch_streak += 1;
                    } else {
                        unchanged_epoch_streak = 0;
                    }
                    trace.push(ActionTraceEntry {
                        step,
                        epoch_before,
                        epoch_after,
                        tool_name: tool_name.clone(),
                        outcome_summary: format!("ok -> epoch {}", epoch_after.0),
                        keyframe_path: None,
                    });
                    current_snap = next_snap;
                    (
                        format!(
                            "Action `{tool_name}` succeeded. New epoch={}",
                            epoch_after.0
                        ),
                        false,
                    )
                }
                Err(err) => {
                    unchanged_epoch_streak += 1;
                    trace.push(ActionTraceEntry {
                        step,
                        epoch_before,
                        epoch_after: epoch_before,
                        tool_name: tool_name.clone(),
                        outcome_summary: format!("error: {err}"),
                        keyframe_path: None,
                    });
                    (format!("Action `{tool_name}` failed: {err}"), true)
                }
            };

            history.push(ChatMessage {
                role: MessageRole::Tool,
                parts: vec![ContentPart::ToolResult {
                    call_id,
                    content: tool_msg,
                    is_error,
                }],
                cache_breakpoint: false,
            });

            if unchanged_epoch_streak == 2 {
                force_vision_next_step = true;
                let _ = self
                    .progress_tx
                    .send(SubagentProgressEvent::VisionEscalation {
                        step,
                        reason: "Two consecutive actions did not mutate DomEpoch".into(),
                    })
                    .await;
            } else if unchanged_epoch_streak >= 4 {
                return self.finish_artifact(
                    SubagentStatus::NeedsHumanIntervention,
                    current_snap.url,
                    Value::Null,
                    "Stopped automatically: page state remained unchanged after visual retry."
                        .into(),
                    trace,
                );
            }
        }

        self.finish_artifact(
            SubagentStatus::BudgetExhausted,
            current_snap.url,
            Value::Null,
            format!(
                "Reached max_steps ({}) before done condition was met.",
                self.task.max_steps
            ),
            trace,
        )
    }

    async fn await_if_user_taken_over(
        &mut self,
        tab: &dyn SubagentTabHandle,
        current_snap: &mut SemanticSnapshot,
    ) -> Result<(), SubagentStatus> {
        let mut paused_once = false;
        loop {
            // Snapshot the state first: the watch::Ref from borrow() would
            // otherwise stay alive across the match arms and conflict with
            // the &mut borrow in changed().await below (E0502).
            let state = *self.handoff_rx.borrow();
            match state {
                HandoffState::Running => {
                    if paused_once {
                        if let Ok(fresh) = tab.snapshot(true).await {
                            *current_snap = fresh;
                            let _ = self
                                .progress_tx
                                .send(SubagentProgressEvent::ResumedFromHumanTakeover {
                                    new_epoch: current_snap.epoch,
                                })
                                .await;
                        }
                    }
                    return Ok(());
                }
                HandoffState::Cancelled => return Err(SubagentStatus::Cancelled),
                HandoffState::UserTakenOver => {
                    if !paused_once {
                        paused_once = true;
                        let _ = self
                            .progress_tx
                            .send(SubagentProgressEvent::PausedForHumanTakeover {
                                reason: "User took over active tab".into(),
                            })
                            .await;
                    }
                    if self.handoff_rx.changed().await.is_err() {
                        return Err(SubagentStatus::Cancelled);
                    }
                }
            }
        }
    }

    fn finish_artifact(
        &self,
        status: SubagentStatus,
        final_url: String,
        extracted_result: Value,
        summary: String,
        trace: Vec<ActionTraceEntry>,
    ) -> SubagentArtifact {
        let total_steps = trace.len() as u32;
        let _ = self
            .progress_tx
            .try_send(SubagentProgressEvent::Completed { status });
        SubagentArtifact {
            task_id: self.task.task_id.clone(),
            status,
            final_url,
            extracted_result,
            summary,
            trace,
            total_steps,
        }
    }
}

fn first_tool_call(parts: &[ContentPart]) -> Option<(String, String, Value)> {
    parts.iter().find_map(|p| match p {
        ContentPart::ToolCall { id, name, arguments } => {
            Some((id.clone(), name.clone(), arguments.clone()))
        }
        _ => None,
    })
}

fn trim_subagent_history(history: &mut Vec<ChatMessage>, max_recent: usize) {
    if history.len() > max_recent + 1 {
        let drain_end = history.len() - max_recent;
        history.drain(1..drain_end);
    }
}
