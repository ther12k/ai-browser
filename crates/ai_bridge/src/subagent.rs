use ipc_proto::messages::{AgentAction, DiffError};
use ipc_proto::types::{
    DomEpoch, NavigationId, ObservationEnvelope, SemanticDiff, SnapshotEpochs, TabId,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

use crate::framing::NonceFramer;
use crate::policy::{PolicyEngine, SessionPolicy};
use crate::provider::{ChatMessage, ContentPart, MessageRole, ModelTier, ReasoningEffort};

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
    Started {
        task_id: String,
        tab_id: TabId,
        goal: String,
    },
    StepStarted {
        step: u32,
        tier: ModelTier,
        summary: String,
    },
    WaitingForUserApproval {
        step: u32,
        action_summary: String,
    },
    PausedForHumanTakeover {
        reason: String,
    },
    ResumedFromHumanTakeover {
        new_epoch: DomEpoch,
    },
    VisionEscalation {
        step: u32,
        reason: String,
    },
    Completed {
        status: SubagentStatus,
    },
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
    /// Snapshot + navigation identity as ONE envelope
    /// from a single renderer response (Dot P2-01 on
    /// PR #93); there is deliberately no separate
    /// navigation re-read on this trait.
    async fn snapshot(&self, viewport_only: bool) -> Result<ObservationEnvelope, String>;
    async fn capture_som_png_base64(&self) -> Result<String, String>;
    /// Diff from the observation at `since`; the returned
    /// pair is where the diff lands and must equal the pair
    /// being presented before the diff may be framed
    /// (Dot P2-03 on PR #86).
    async fn diff_since(
        &self,
        since: SnapshotEpochs,
        since_navigation: NavigationId,
    ) -> Result<
        (
            Result<SemanticDiff, DiffError>,
            SnapshotEpochs,
            NavigationId,
        ),
        String,
    >;
    async fn navigate(
        &self,
        policy: &mut PolicyEngine,
        url: &str,
    ) -> Result<ObservationEnvelope, String>;
    /// Policy-gated session-history traversal
    /// (ADR-0082): back / forward / reload, each
    /// evaluated on the exact target URL and
    /// returning the fresh ObservationEnvelope.
    async fn go_back(&self, policy: &mut PolicyEngine) -> Result<ObservationEnvelope, String>;
    async fn go_forward(&self, policy: &mut PolicyEngine) -> Result<ObservationEnvelope, String>;
    async fn reload(&self, policy: &mut PolicyEngine) -> Result<ObservationEnvelope, String>;
    async fn execute_gated_action(
        &self,
        policy: &mut PolicyEngine,
        expected: SnapshotEpochs,
        action: AgentAction,
    ) -> Result<ObservationEnvelope, String>;
    /// Pump queued history or assign/href requests through policy.
    /// Returns the latest committed observation, if any. Mock handles
    /// default to no queue.
    async fn pump_page_history_traversals(
        &self,
        _policy: &mut PolicyEngine,
    ) -> Result<Option<ObservationEnvelope>, String> {
        Ok(None)
    }
}

/// A diff may be framed only when it is bound to the exact
/// observation pair being presented: base is the previous
/// DOM epoch, and both the diff's new epoch and the
/// renderer's destination pair equal the current pair
/// (Dot P2-03 on PR #86). A scroll-only layout advance
/// between the diff and the snapshot therefore falls back
/// to a full snapshot instead of framing a mismatched diff.
fn diff_matches_observation(
    prev: SnapshotEpochs,
    prev_navigation: NavigationId,
    current: SnapshotEpochs,
    current_navigation: NavigationId,
    diff: &SemanticDiff,
    destination: SnapshotEpochs,
    destination_navigation: NavigationId,
) -> bool {
    // Same navigation end to end (ADR-0075): a same-URL
    // reload reallocates node ids, so its diff can never
    // be framed against the previous document.
    prev_navigation != NavigationId(0)
        && prev_navigation == current_navigation
        && destination_navigation == current_navigation
        && diff.base_epoch == prev.dom
        && diff.new_epoch == current.dom
        && destination == current
}

pub struct BrowserSubagent {
    task: BrowserSubagentTask,
    policy: PolicyEngine,
    framer: NonceFramer,
    handoff_rx: watch::Receiver<HandoffState>,
    progress_tx: mpsc::Sender<SubagentProgressEvent>,
}

impl BrowserSubagent {
    /// Spawn a subagent under capability attenuation
    /// (#138): the task description is delegation
    /// input — in the orchestrator wiring it is model
    /// output, which untrusted page content can
    /// steer — so it may only NARROW the operator's
    /// `base_policy`, never expand it.
    ///
    /// - `allowed_domains` may name only origins in
    ///   the operator's own record (`base_policy`
    ///   allowed origins / task origin); anything
    ///   else is dropped, so a steered delegation
    ///   cannot pre-approve a cross-origin
    ///   destination and skip the confirmation modal.
    ///   The task's `start_url` is a proposal that
    ///   passes the ordinary navigation gate — it
    ///   contributes nothing to the ceiling. A shell
    ///   owner with a trusted start origin grants it
    ///   separately in `base_policy` (see
    ///   `SessionPolicy::allow_operator_start_origin`).
    /// - `denied_domains` always extend the block
    ///   list (narrowing is always safe), and blocked
    ///   wins over allowed.
    /// - `max_steps` is clamped to the operator's
    ///   action budget.
    /// - `SharedUserSession` is downgraded to
    ///   `IsolatedEphemeral`: no delegation input can
    ///   grant shared-session access (G-REAL / #146
    ///   own that decision, with Rizky approval).
    pub fn spawn_new(
        mut task: BrowserSubagentTask,
        base_policy: SessionPolicy,
        handoff_rx: watch::Receiver<HandoffState>,
        progress_tx: mpsc::Sender<SubagentProgressEvent>,
    ) -> Self {
        let mut scoped = base_policy;
        task.max_steps = task.max_steps.min(scoped.max_actions_per_turn);
        scoped.max_actions_per_turn = task.max_steps;
        scoped
            .blocked_origins
            .extend(task.denied_domains.iter().cloned());
        // Ceiling from the operator record only
        // (Dot #167 P1): no task field — start_url
        // included — may widen it.
        let mut ceiling: HashSet<String> = scoped.allowed_origins.clone();
        if let Some(task_origin) = &scoped.task_origin {
            ceiling.insert(task_origin.clone());
        }
        for origin in &task.allowed_domains {
            if ceiling.contains(origin) && !scoped.blocked_origins.contains(origin) {
                scoped.allowed_origins.insert(origin.clone());
            }
        }
        if matches!(task.profile_isolation, ProfileIsolation::SharedUserSession) {
            task.profile_isolation = ProfileIsolation::IsolatedEphemeral;
        }

        Self {
            task,
            policy: PolicyEngine::new(scoped),
            framer: NonceFramer::new_for_turn(16_384),
            handoff_rx,
            progress_tx,
        }
    }

    /// Effective profile isolation after attenuation:
    /// delegation input can never raise this to
    /// `SharedUserSession`.
    pub fn profile_isolation(&self) -> ProfileIsolation {
        self.task.profile_isolation
    }

    /// Origins pre-approved for cross-origin
    /// navigation after attenuation — operator
    /// record only. Shell-visible evidence for the
    /// delegation ceiling; never a page/agent tool.
    pub fn approved_origins(&self) -> Vec<String> {
        self.policy.navigation_gate(None).approved_origins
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
        let mut last_observed: Option<(SnapshotEpochs, String, NavigationId)> = None;
        // Index in `history` of the latest full-snapshot observation,
        // or None when no snapshot is in the (trimmed) history. A diff
        // is only sent while this is Some: the snapshot is the oldest
        // observation in the chain, so while it survives, every later
        // diff survives too. `prev_observation_truncated` records
        // whether the last framed observation was cut short by the
        // token budget — a truncated base must be re-sent whole.
        let mut snapshot_index: Option<usize> = None;
        let mut prev_observation_truncated = false;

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

        // Page request queued by an inline
        // script during the initial navigation
        // (ADR-0091) pumps before the first observation,
        // through the same policy gate as any action.
        if let Ok(Some(pumped)) = tab.pump_page_history_traversals(&mut self.policy).await {
            current_snap = pumped;
        }

        for step in 1..=self.task.max_steps {
            if Instant::now() >= deadline {
                return self.finish_artifact(
                    SubagentStatus::BudgetExhausted,
                    current_snap.url.clone(),
                    Value::Null,
                    "Subagent time budget exceeded before done condition was met.".into(),
                    trace,
                );
            }

            if let Err(cancelled_status) =
                self.await_if_user_taken_over(tab, &mut current_snap).await
            {
                return self.finish_artifact(
                    cancelled_status,
                    current_snap.url.clone(),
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
            // compact diff since the last observed epoch — but only
            // while the model still holds the observation chain that
            // makes the diff interpretable: the last full snapshot
            // must still be in the (trimmed) history, and the previous
            // observation must not have been cut short by the token
            // budget. Any failure — expired ring epoch, transport
            // error, a new URL, vision, a trimmed reference snapshot,
            // or a truncated previous observation — falls back cleanly
            // to a full snapshot. (Review 1/3 on PR #4: a diff chain
            // whose base snapshot was trimmed is meaningless to the
            // model.)
            //
            // The snapshot check is a PREDICTION, not a look at the
            // current index: the observation is pushed and the history
            // trimmed below, in this same step, before the model call
            // — so a snapshot that survives until now can still be
            // drained by this step's own trim. Checking only
            // `snapshot_index.is_some()` sent a diff on exactly that
            // turn, leaving the model a diff whose base snapshot was
            // no longer in the history it was given; the fallback to
            // a full snapshot only arrived one turn late. (Review 2/3
            // on PR #4, 87/100.) `snapshot_survives_this_step`
            // predicts the post-push, post-trim state and falls back
            // to a full snapshot in the same turn the reference
            // would be trimmed.
            let current_navigation = current_snap.navigation_id;
            let (observation, is_snapshot) = match &last_observed {
                Some((prev_epochs, prev_url, prev_navigation))
                    if *prev_url == current_snap.url
                        && *prev_navigation == current_navigation
                        && *prev_epochs != current_snap.epochs()
                        && !needs_vision
                        && snapshot_survives_this_step(snapshot_index, history.len(), 12)
                        && !prev_observation_truncated =>
                {
                    match tab.diff_since(*prev_epochs, *prev_navigation).await {
                        Ok((Ok(diff), destination, destination_navigation))
                            if diff_matches_observation(
                                *prev_epochs,
                                *prev_navigation,
                                current_snap.epochs(),
                                current_navigation,
                                &diff,
                                destination,
                                destination_navigation,
                            ) =>
                        {
                            (
                                self.framer
                                    .frame_observed_diff(&diff, &current_snap.readonly_nodes),
                                false,
                            )
                        }
                        _ => (self.framer.frame_observed_snapshot(&current_snap), true),
                    }
                }
                _ => (self.framer.frame_observed_snapshot(&current_snap), true),
            };
            last_observed = Some((
                current_snap.epochs(),
                current_snap.url.clone(),
                current_navigation,
            ));
            prev_observation_truncated = self.framer.was_truncated(&observation);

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
            if is_snapshot {
                // Record where the reference snapshot lives so the
                // next step can tell whether the trim below (or a
                // later one) removed it.
                snapshot_index = Some(history.len() - 1);
            }

            let drained = trim_subagent_history(&mut history, 12);
            snapshot_index = adjust_snapshot_index(snapshot_index, drained);

            let resp = match router
                .complete_for_tier(
                    tier,
                    &current_snap.url.clone(),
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
                        current_snap.url.clone(),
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
                    current_snap.url.clone(),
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
                    current_snap.url.clone(),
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
                    current_snap.url.clone(),
                    Value::Null,
                    reason,
                    trace,
                );
            }

            let epochs_before = current_snap.epochs();
            let epoch_before = epochs_before.dom;
            let exec_result = if tool_name == "navigate_history" {
                // ADR-0082: history traversal is gated
                // on the peeked destination, not a
                // snapshot node, so it bypasses
                // parse_agent_action entirely.
                match crate::tools::parse_history_direction(&args) {
                    Ok(crate::tools::HistoryToolDirection::Back) => {
                        tab.go_back(&mut self.policy).await
                    }
                    Ok(crate::tools::HistoryToolDirection::Forward) => {
                        tab.go_forward(&mut self.policy).await
                    }
                    Ok(crate::tools::HistoryToolDirection::Reload) => {
                        tab.reload(&mut self.policy).await
                    }
                    Err(parse_err) => Err(parse_err),
                }
            } else {
                match crate::tools::parse_agent_action(&tool_name, &args) {
                    Ok(action) => {
                        tab.execute_gated_action(&mut self.policy, epochs_before, action)
                            .await
                    }
                    Err(parse_err) => Err(parse_err),
                }
            };

            let (tool_msg, is_error) = match exec_result {
                Ok(next_snap) => {
                    let epoch_after = next_snap.epoch;
                    // A scroll action legitimately moves
                    // only the layout epoch; the stuck-loop
                    // streak counts a fully unchanged pair,
                    // not an unchanged DOM (ADR-0070).
                    if next_snap.epochs() == epochs_before {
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

            // Drain page requests the action
            // queued (ADR-0091/0094) before the next
            // observation: a same-document JS back() the
            // gate honours is part of this step's outcome,
            // never a surprise mid-observation.
            if let Ok(Some(pumped)) = tab.pump_page_history_traversals(&mut self.policy).await {
                current_snap = pumped;
            }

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
                        reason:
                            "Two consecutive actions changed neither DomEpoch nor LayoutPaintEpoch"
                                .into(),
                    })
                    .await;
            } else if unchanged_epoch_streak >= 4 {
                return self.finish_artifact(
                    SubagentStatus::NeedsHumanIntervention,
                    current_snap.url.clone(),
                    Value::Null,
                    "Stopped automatically: page state remained unchanged after visual retry."
                        .into(),
                    trace,
                );
            }
        }

        self.finish_artifact(
            SubagentStatus::BudgetExhausted,
            current_snap.url.clone(),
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
        current_snap: &mut ObservationEnvelope,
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
        ContentPart::ToolCall {
            id,
            name,
            arguments,
        } => Some((id.clone(), name.clone(), arguments.clone())),
        _ => None,
    })
}

/// Keeps the system prompt plus the `max_recent` most recent messages.
/// Returns how many messages were drained, so callers tracking an
/// index into the history (e.g. the latest full snapshot) can adjust
/// it — or notice the tracked message is gone.
fn trim_subagent_history(history: &mut Vec<ChatMessage>, max_recent: usize) -> usize {
    if history.len() > max_recent + 1 {
        let drain_end = history.len() - max_recent;
        history.drain(1..drain_end);
        drain_end - 1
    } else {
        0
    }
}

/// Adjusts the recorded index of the latest full-snapshot observation
/// after a trim drained `drained` messages (indices 1..=`drained`).
/// Returns None when the snapshot itself was drained — or when the
/// index was never a snapshot (index 0 is the system prompt) — so the
/// next observation falls back to a full snapshot; otherwise shifts
/// the index down by the drained count.
fn adjust_snapshot_index(snapshot_index: Option<usize>, drained: usize) -> Option<usize> {
    snapshot_index.and_then(|i| {
        if i == 0 || i <= drained {
            None
        } else {
            Some(i - drained)
        }
    })
}

/// Predicts whether the latest full-snapshot observation will still
/// be in the history after THIS step's observation is pushed and the
/// history is trimmed to `max_recent` messages — i.e. whether a diff
/// sent this turn would still have its reference snapshot when the
/// model reads it. `history_len` is the length before the push.
/// After the push the length is `history_len + 1`, and the trim
/// drains `history_len.saturating_sub(max_recent)` messages from the
/// front (indices 1..=drained), so the snapshot at index `i`
/// survives iff `i > drained`. (Review 2/3 on PR #4: deciding from
/// the pre-push index alone sent a diff on the very turn this step's
/// own trim removed its base snapshot, and the full-snapshot
/// fallback only arrived one turn late.)
fn snapshot_survives_this_step(
    snapshot_index: Option<usize>,
    history_len: usize,
    max_recent: usize,
) -> bool {
    match snapshot_index {
        None => false,
        Some(i) => i > history_len.saturating_sub(max_recent),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ipc_proto::types::{
        AgentNodeId, LayoutPaintEpoch, Rect, SemanticNode, SemanticRole, TaintedText,
        VisibilityState,
    };

    fn text_message(role: MessageRole, text: &str) -> ChatMessage {
        ChatMessage {
            role,
            parts: vec![ContentPart::Text(text.to_string())],
            cache_breakpoint: false,
        }
    }

    fn test_node(id: u32, name: &str) -> SemanticNode {
        SemanticNode {
            id: AgentNodeId(id),
            parent: None,
            role: SemanticRole::Button,
            name: TaintedText::from_untrusted(name.to_string()),
            value: None,
            href: None,
            bounds: Rect {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 30.0,
            },
            visibility: VisibilityState::Visible,
            interactive: true,
            disabled: false,
            focused: false,
            checked: None,
            actionable: true,
            occluded_by: None,
        }
    }

    #[test]
    fn trim_keeps_system_prompt_and_last_twelve() {
        // System prompt plus 8 (observation, response) pairs = 17.
        let mut history = vec![text_message(MessageRole::System, "system")];
        for i in 0..8 {
            history.push(text_message(MessageRole::User, &format!("obs {i}")));
            history.push(text_message(MessageRole::Assistant, &format!("resp {i}")));
        }
        let drained = trim_subagent_history(&mut history, 12);
        assert_eq!(drained, 4, "17 - 13 kept must drain 4");
        assert_eq!(history.len(), 13, "system prompt + last 12");
        assert_eq!(history[0].role, MessageRole::System);
        // The oldest kept observation is obs 2: obs 0/1 and their
        // responses were drained.
        assert!(
            matches!(&history[1].parts[0], ContentPart::Text(t) if t == "obs 2"),
            "oldest kept message must be obs 2, got: {:?}",
            history[1]
        );
    }

    #[test]
    fn trim_returns_zero_when_already_short() {
        let mut history = vec![text_message(MessageRole::System, "system")];
        for i in 0..5 {
            history.push(text_message(MessageRole::User, &format!("obs {i}")));
        }
        let drained = trim_subagent_history(&mut history, 12);
        assert_eq!(drained, 0);
        assert_eq!(history.len(), 6, "short history must be untouched");
    }

    #[test]
    fn adjust_snapshot_index_tracks_trim() {
        // Untouched when nothing drained.
        assert_eq!(adjust_snapshot_index(Some(7), 0), Some(7));
        // Shifted down by the drained count.
        assert_eq!(adjust_snapshot_index(Some(5), 3), Some(2));
        // Drained when the snapshot sat inside the drained range
        // (indices 1..=drained).
        assert_eq!(adjust_snapshot_index(Some(3), 3), None);
        assert_eq!(adjust_snapshot_index(Some(1), 3), None);
        // Index 0 is the system prompt, never a snapshot.
        assert_eq!(adjust_snapshot_index(Some(0), 0), None);
        // No snapshot tracked stays untracked.
        assert_eq!(adjust_snapshot_index(None, 3), None);
    }

    #[test]
    fn snapshot_survives_this_step_predicts_trim() {
        // No snapshot tracked: never a diff, whatever the length.
        assert!(!snapshot_survives_this_step(None, 4, 12));
        assert!(!snapshot_survives_this_step(None, 20, 12));
        // Short history: the push stays inside the window, so no
        // drain and any snapshot survives.
        assert!(snapshot_survives_this_step(Some(1), 4, 12));
        assert!(snapshot_survives_this_step(Some(1), 12, 12));
        // Boundary: len 13, the push makes 14, the trim drains 1
        // (index 1) — a snapshot sitting at index 1 is gone.
        assert!(!snapshot_survives_this_step(Some(1), 13, 12));
        // Len 14, the push makes 15, the trim drains 2 — a snapshot
        // at index 2 is drained, one at index 3 survives.
        assert!(!snapshot_survives_this_step(Some(2), 14, 12));
        assert!(snapshot_survives_this_step(Some(3), 14, 12));
        // A deeper snapshot survives a bigger drain.
        assert!(snapshot_survives_this_step(Some(12), 15, 12));
    }

    #[test]
    fn snapshot_reference_falls_back_after_trim_in_replayed_loop() {
        // Replays the run loop's push/trim bookkeeping (3 messages per
        // step: observation + assistant call + tool result) and proves
        // the diff decision flips to a full snapshot in the SAME turn
        // the reference snapshot would be trimmed — not one turn
        // late. (Review 2/3 on PR #4: the pre-push check sent a
        // diff on step 5 whose base snapshot the step-5 trim then
        // removed, and the fallback only arrived on step 6.)
        let mut history = vec![text_message(MessageRole::System, "system")];
        let mut snapshot_index: Option<usize> = None;
        let mut decisions = Vec::new();
        for step in 1..=6 {
            // Decision first, predicting whether this step's own
            // push+trim would remove the reference snapshot.
            let send_diff = snapshot_survives_this_step(snapshot_index, history.len(), 12);
            decisions.push(send_diff);
            let is_snapshot = !send_diff;
            history.push(text_message(MessageRole::User, &format!("obs {step}")));
            if is_snapshot {
                snapshot_index = Some(history.len() - 1);
            }
            let drained = trim_subagent_history(&mut history, 12);
            snapshot_index = adjust_snapshot_index(snapshot_index, drained);
            history.push(text_message(MessageRole::Assistant, "call"));
            history.push(text_message(MessageRole::Tool, "result"));
        }
        assert_eq!(
            decisions,
            [false, true, true, true, false, true],
            "step 5 must send a full snapshot in the same turn its old \
             reference would be trimmed, and step 6 must diff again off \
             the fresh step-5 snapshot"
        );
    }

    #[test]
    fn framer_marks_truncated_observations() {
        let tiny = NonceFramer::new_for_turn(64);
        let diff = SemanticDiff {
            base_epoch: DomEpoch(2),
            new_epoch: DomEpoch(3),
            added: vec![test_node(1, "Continue"), test_node(2, "Checkout")],
            updated: Vec::new(),
            removed: Vec::new(),
        };
        let framed = tiny.frame_diff(&diff);
        assert!(
            framed.contains(NonceFramer::TRUNCATED_MARKER),
            "a diff over the 64-byte budget must carry the marker, got: {framed}"
        );
        assert!(tiny.was_truncated(&framed));
        let roomy = NonceFramer::new_for_turn(16_384);
        let framed = roomy.frame_diff(&diff);
        assert!(
            !framed.contains(NonceFramer::TRUNCATED_MARKER),
            "a diff inside the budget must not carry the marker"
        );
        assert!(!roomy.was_truncated(&framed));
    }
    #[test]
    fn framed_diff_carries_readonly_metadata() {
        // Dot #89 loop 2 P3: diff observations must name
        // readonly nodes like full snapshots do.
        let framer = NonceFramer::new_for_turn(16_384);
        let diff = SemanticDiff {
            base_epoch: DomEpoch(2),
            new_epoch: DomEpoch(3),
            added: Vec::new(),
            updated: vec![test_node(1, "Locked"), test_node(2, "Open")],
            removed: Vec::new(),
        };
        let framed = framer.frame_observed_diff(&diff, &[AgentNodeId(1)]);
        let locked = framed
            .lines()
            .find(|line| line.contains("[#1]"))
            .expect("locked line");
        assert!(locked.contains("readonly=true"), "{locked}");
        let open = framed
            .lines()
            .find(|line| line.contains("[#2]"))
            .expect("open line");
        assert!(!open.contains("readonly=true"), "{open}");
    }

    #[test]
    fn diff_destination_pair_mismatch_rejected() {
        // Dot P2-03: a diff landing on a different layout
        // epoch than the observation being presented (a
        // scroll landed in between) must not be framed.
        let prev = SnapshotEpochs {
            dom: DomEpoch(2),
            layout: LayoutPaintEpoch(5),
        };
        let current = SnapshotEpochs {
            dom: DomEpoch(3),
            layout: LayoutPaintEpoch(7),
        };
        let diff = SemanticDiff {
            base_epoch: DomEpoch(2),
            new_epoch: DomEpoch(3),
            added: Vec::new(),
            updated: Vec::new(),
            removed: Vec::new(),
        };
        assert!(diff_matches_observation(
            prev,
            NavigationId(1),
            current,
            NavigationId(1),
            &diff,
            current,
            NavigationId(1)
        ));
        let scrolled_destination = SnapshotEpochs {
            dom: DomEpoch(3),
            layout: LayoutPaintEpoch(6),
        };
        assert!(!diff_matches_observation(
            prev,
            NavigationId(1),
            current,
            NavigationId(1),
            &diff,
            scrolled_destination,
            NavigationId(1)
        ));
        let wrong_base = SemanticDiff {
            base_epoch: DomEpoch(1),
            ..diff.clone()
        };
        assert!(!diff_matches_observation(
            prev,
            NavigationId(1),
            current,
            NavigationId(1),
            &wrong_base,
            current,
            NavigationId(1)
        ));
        // Same-URL reload race (Dot P3 on PR #93): URL
        // and epochs line up but the navigation changed,
        // so the diff must not be framed.
        assert!(!diff_matches_observation(
            prev,
            NavigationId(1),
            current,
            NavigationId(2),
            &diff,
            current,
            NavigationId(2)
        ));
        // Unknown identity never binds (Dot P3): 0 == 0
        // is not a match, fall back to a full snapshot.
        assert!(!diff_matches_observation(
            prev,
            NavigationId(0),
            current,
            NavigationId(0),
            &diff,
            current,
            NavigationId(0)
        ));
    }

    #[test]
    fn delegation_input_cannot_expand_operator_capability() {
        // #138 attenuation: a steered delegation naming
        // a new allowed origin, a bigger budget, and a
        // shared session gains none of them; narrowing
        // (denied domains) and the operator/start
        // origins still work (positive control).
        let mut base = SessionPolicy::default();
        base.allowed_origins
            .insert("https://operator.test".to_string());
        base.task_origin = Some("https://task.test".to_string());
        let task = BrowserSubagentTask {
            task_id: "attenuation".into(),
            goal: "g".into(),
            start_url: Some("https://start.test/page".into()),
            done_condition: "d".into(),
            allowed_domains: [
                "https://evil.test".to_string(),
                "https://operator.test".to_string(),
                "https://start.test".to_string(),
                "https://task.test".to_string(),
                "https://denied.test".to_string(),
            ]
            .into_iter()
            .collect(),
            denied_domains: ["https://denied.test".to_string()].into_iter().collect(),
            profile_isolation: ProfileIsolation::SharedUserSession,
            max_steps: 10_000,
            timeout_secs: 30,
            record_keyframes: false,
        };
        let (_handoff_tx, handoff_rx) = watch::channel(HandoffState::Running);
        let (progress_tx, _progress_rx) = mpsc::channel(1);
        let mut agent = BrowserSubagent::spawn_new(task, base, handoff_rx, progress_tx);
        assert_eq!(
            agent.profile_isolation(),
            ProfileIsolation::IsolatedEphemeral
        );
        let gate = agent.policy.navigation_gate(None);
        assert!(
            !gate
                .approved_origins
                .contains(&"https://evil.test".to_string()),
            "steered allowed origin must not be pre-approved: {gate:?}"
        );
        assert!(gate
            .approved_origins
            .contains(&"https://operator.test".to_string()));
        assert!(
            !gate
                .approved_origins
                .contains(&"https://start.test".to_string()),
            "task start_url origin must not widen the ceiling: {gate:?}"
        );
        assert!(gate
            .approved_origins
            .contains(&"https://task.test".to_string()));
        assert!(gate
            .blocked_origins
            .contains(&"https://denied.test".to_string()));
        assert!(
            !gate
                .approved_origins
                .contains(&"https://denied.test".to_string()),
            "blocked wins over allowed"
        );
        // Budget clamped to the operator default (25):
        // the 26th action hard-denies.
        let snapshot = ipc_proto::types::SemanticSnapshot {
            epoch: DomEpoch(1),
            url: "https://start.test/page".into(),
            title: TaintedText::from_untrusted("t".into()),
            viewport: Rect {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            },
            scroll_offset: (0.0, 0.0),
            nodes: vec![],
            has_opaque_canvas_or_webgl: false,
        };
        for step in 1..=25 {
            assert_eq!(
                agent.policy.evaluate_action(
                    DomEpoch(1),
                    &AgentAction::ScrollBy {
                        delta_x: 0.0,
                        delta_y: 10.0,
                    },
                    &snapshot,
                ),
                crate::policy::PolicyDecision::AutoAllow,
                "step {step} within operator budget"
            );
        }
        assert!(matches!(
            agent.policy.evaluate_action(
                DomEpoch(1),
                &AgentAction::ScrollBy {
                    delta_x: 0.0,
                    delta_y: 10.0,
                },
                &snapshot,
            ),
            crate::policy::PolicyDecision::HardDeny(_)
        ));
    }
}
