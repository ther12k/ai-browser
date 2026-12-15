//! End-to-end test: `BrowserSubagent` -> `PolicyEngine` -> `GatedTabClient`
//! -> `ipc_proto::framing` -> in-process loopback `TcpListener` simulating
//! `tab_renderer`.
//!
//! The mock renderer serves a safe "Continue" button (node 1) and a
//! high-impact "Checkout" button (node 2), and advances `DomEpoch` on every
//! action. The deterministic mock LLM: step 1 clicks the safe button
//! (auto-allow + epoch advance), step 2 clicks "Checkout" (ModalPrompt
//! fires, pauses until approved, then executes), step 3 calls `finish_task`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ai_bridge::dispatch::ModalPrompt;
use ai_bridge::provider::{
    CompletionRequest, CompletionResponse, ContentPart, LlmProvider, ModelCapabilities, ModelTier,
    ProviderError,
};
use ai_bridge::router::{ModelEndpoint, ModelRouter};
use ai_bridge::subagent::{
    BrowserSubagent, BrowserSubagentTask, HandoffState, ProfileIsolation, SubagentProgressEvent,
    SubagentStatus, SubagentTabHandle,
};
use ai_bridge::tab_client::GatedTabClient;
use async_trait::async_trait;
use ipc_proto::framing::{read_frame, write_frame};
use ipc_proto::messages::{IpcEnvelope, RendererToShell, ShellToRenderer};
use ipc_proto::types::{
    AgentNodeId, DomEpoch, LayoutPaintEpoch, NavigationId, ObservedSnapshot, Rect, SemanticNode,
    SemanticRole, SemanticSnapshot, TabId, TaintedText, VisibilityState,
};
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};

fn snapshot(epoch: DomEpoch, url: &str) -> SemanticSnapshot {
    let node = |id: u32, name: &str| SemanticNode {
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
    };
    SemanticSnapshot {
        epoch,
        url: url.to_string(),
        title: TaintedText::from_untrusted("Test Page".to_string()),
        viewport: Rect {
            x: 0.0,
            y: 0.0,
            width: 920.0,
            height: 760.0,
        },
        scroll_offset: (0.0, 0.0),
        nodes: vec![node(1, "Continue"), node(2, "Checkout")],
        has_opaque_canvas_or_webgl: false,
    }
}

/// Minimal `tab_renderer` stand-in: speaks `IpcEnvelope` framing over the
/// accepted socket, advances `DomEpoch` on navigation/actions, and emits an
/// unsolicited `DomEpochAdvanced` push after every successful action.
///
/// The epoch lives in `shared_epoch` so a test can mutate it while the
/// subagent is paused (simulating a human completing a login/CAPTCHA in
/// the live tab) and verify the subagent resyncs to the fresh epoch.
///
/// With `advance_on_action == false` the mock simulates a broken/
/// unresponsive control: `PerformAction` still returns `Ok`, but the DOM
/// never mutates, so the epoch stays put and no `DomEpochAdvanced` push
/// is emitted — the exact stuck-loop input the Vision Escalation circuit
/// breaker must detect.
/// `diff_floor` models the renderer's diff-ring eviction: epochs older
/// than the floor are no longer available, so `DiffSemanticTree` for
/// them answers `DiffError::EpochExpired`. Tests start it at
/// `DomEpoch(0)` (nothing evicted) and may advance it to force the
/// subagent's fallback to a full snapshot.
async fn mock_renderer(
    listener: TcpListener,
    shared_epoch: Arc<Mutex<DomEpoch>>,
    advance_on_action: bool,
    diff_floor: Arc<Mutex<DomEpoch>>,
) {
    let (mut stream, _) = listener.accept().await.expect("accept mock renderer");
    let mut tab_id;
    let mut url = "https://example.com/".to_string();

    loop {
        let env: IpcEnvelope<ShellToRenderer> = match read_frame(&mut stream).await {
            Ok(env) => env,
            Err(_) => break, // Client disconnected.
        };
        tab_id = env.tab_id;
        let req_id = env.request_id;
        match env.payload {
            ShellToRenderer::GetSemanticTree { .. } => {
                let epoch = *shared_epoch.lock().expect("mock epoch lock");
                let reply = IpcEnvelope {
                    tab_id,
                    request_id: req_id,
                    payload: RendererToShell::SemanticTree {
                        observed: ObservedSnapshot {
                            snapshot: snapshot(epoch, &url),
                            layout_epoch: LayoutPaintEpoch(epoch.0),
                            content_valid: true,
                            readonly_nodes: Vec::new(),
                            form_actions: Vec::new(),
                            form_post_bodies: Vec::new(),
                            form_post_field_lens: Vec::new(),
                            link_destinations: Vec::new(),
                        },
                        navigation_id: NavigationId(1),
                    },
                };
                if write_frame(&mut stream, &reply).await.is_err() {
                    break;
                }
            }
            ShellToRenderer::Navigate {
                url: new_url,
                gate: _,
            } => {
                url = new_url;
                let epoch = {
                    let mut guard = shared_epoch.lock().expect("mock epoch lock");
                    *guard = DomEpoch(guard.0 + 1);
                    *guard
                };
                let reply = IpcEnvelope {
                    tab_id,
                    request_id: req_id,
                    payload: RendererToShell::NavigationCommitted {
                        url: url.clone(),
                        title: TaintedText::from_untrusted("Test Page".to_string()),
                        epoch,
                        layout_epoch: LayoutPaintEpoch(epoch.0),
                        navigation_id: NavigationId(2),
                    },
                };
                if write_frame(&mut stream, &reply).await.is_err() {
                    break;
                }
            }
            ShellToRenderer::PerformAction {
                expected_epoch,
                expected_layout_epoch,
                action,
                gate: _,
            } => {
                let epoch = *shared_epoch.lock().expect("mock epoch lock");
                let result = if expected_layout_epoch != LayoutPaintEpoch(epoch.0) {
                    Err(ipc_proto::messages::ActionError::StaleLayoutEpoch {
                        expected: expected_layout_epoch,
                        actual: LayoutPaintEpoch(epoch.0),
                    })
                } else if expected_epoch != epoch {
                    Err(ipc_proto::messages::ActionError::StaleEpoch {
                        expected: expected_epoch,
                        actual: epoch,
                    })
                } else {
                    // Only clicks on known nodes succeed in this mock.
                    let known = matches!(
                        action,
                        ipc_proto::messages::AgentAction::Click { node_id, .. }
                            if node_id == AgentNodeId(1) || node_id == AgentNodeId(2)
                    );
                    if known {
                        if advance_on_action {
                            let new_epoch = DomEpoch(epoch.0 + 1);
                            *shared_epoch.lock().expect("mock epoch lock") = new_epoch;
                            Ok(ipc_proto::messages::ActionOutcome {
                                new_epoch,
                                new_layout_epoch: LayoutPaintEpoch(new_epoch.0),
                                navigation: ipc_proto::messages::NavigationOutcome::NotTriggered,
                                focused_node: None,
                            })
                        } else {
                            // Broken control: the action "succeeds" but the
                            // page never changes, so the epoch stays put.
                            Ok(ipc_proto::messages::ActionOutcome {
                                new_epoch: epoch,
                                new_layout_epoch: LayoutPaintEpoch(epoch.0),
                                navigation: ipc_proto::messages::NavigationOutcome::NotTriggered,
                                focused_node: None,
                            })
                        }
                    } else {
                        Err(ipc_proto::messages::ActionError::NodeNotFound(AgentNodeId(
                            0,
                        )))
                    }
                };
                // Only push DomEpochAdvanced when the epoch actually moved.
                let advanced = result
                    .as_ref()
                    .ok()
                    .filter(|o| o.new_epoch != epoch)
                    .map(|o| o.new_epoch);
                let reply = IpcEnvelope {
                    tab_id,
                    request_id: req_id,
                    payload: RendererToShell::ActionResult(result),
                };
                if write_frame(&mut stream, &reply).await.is_err() {
                    break;
                }
                if let Some(new_epoch) = advanced {
                    let push = IpcEnvelope {
                        tab_id,
                        request_id: None,
                        payload: RendererToShell::DomEpochAdvanced {
                            new_epoch,
                            layout_epoch: LayoutPaintEpoch(new_epoch.0),
                            interactive_nodes_changed: true,
                        },
                    };
                    if write_frame(&mut stream, &push).await.is_err() {
                        break;
                    }
                }
            }
            ShellToRenderer::DiffSemanticTree { since, .. } => {
                let since_epoch = since.dom;
                let epoch = *shared_epoch.lock().expect("mock epoch lock");
                let floor = *diff_floor.lock().expect("mock diff floor lock");
                // Expired when the requested epoch was evicted from the
                // ring (older than the floor) or is more than one epoch
                // behind the current one; otherwise return a compact
                // diff carrying the current first node as "updated".
                let result = if since_epoch < floor || epoch.0.saturating_sub(since_epoch.0) > 1 {
                    Err(ipc_proto::messages::DiffError::EpochExpired {
                        oldest_available: floor,
                    })
                } else {
                    Ok(ipc_proto::types::SemanticDiff {
                        base_epoch: since_epoch,
                        new_epoch: epoch,
                        added: Vec::new(),
                        updated: snapshot(epoch, &url).nodes.into_iter().take(1).collect(),
                        removed: Vec::new(),
                    })
                };
                let reply = IpcEnvelope {
                    tab_id,
                    request_id: req_id,
                    payload: RendererToShell::SemanticDiff {
                        diff: result,
                        destination: ipc_proto::types::SnapshotEpochs {
                            dom: epoch,
                            layout: LayoutPaintEpoch(epoch.0),
                        },
                        destination_navigation: NavigationId(1),
                    },
                };
                if write_frame(&mut stream, &reply).await.is_err() {
                    break;
                }
            }
            ShellToRenderer::CaptureViewport { .. } => {
                let epoch = *shared_epoch.lock().expect("mock epoch lock");
                let reply = IpcEnvelope {
                    tab_id,
                    request_id: req_id,
                    payload: RendererToShell::ViewportCaptured {
                        frame: ipc_proto::types::ShmFrameDescriptor {
                            shm_key: "test-frame".to_string(),
                            width: 100,
                            height: 100,
                            byte_len: 40_000,
                            stride: 400,
                        },
                        epoch,
                        layout_epoch: LayoutPaintEpoch(epoch.0),
                        som_boxes: Vec::new(),
                    },
                };
                if write_frame(&mut stream, &reply).await.is_err() {
                    break;
                }
            }
            _ => {}
        }
    }
}

/// Deterministic scripted provider: click safe button, click Checkout,
/// then finish_task.
struct MockProvider {
    calls: Mutex<usize>,
}

impl MockProvider {
    fn new() -> Self {
        Self {
            calls: Mutex::new(0),
        }
    }
}

#[async_trait]
impl LlmProvider for MockProvider {
    fn id(&self) -> &str {
        "mock"
    }

    fn capabilities(&self, _model_id: &str) -> ModelCapabilities {
        ModelCapabilities {
            max_context_tokens: 4096,
            supports_tools: true,
            supports_vision: false,
            supports_prompt_cache: false,
            supports_reasoning_effort: false,
            is_local: true,
        }
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let mut calls = self.calls.lock().expect("mock calls lock");
        let idx = *calls;
        *calls += 1;
        let part = match idx {
            0 => ContentPart::ToolCall {
                id: "call-1".to_string(),
                name: "click".to_string(),
                arguments: json!({"node_id": 1}),
            },
            1 => ContentPart::ToolCall {
                id: "call-2".to_string(),
                name: "click".to_string(),
                arguments: json!({"node_id": 2}),
            },
            _ => ContentPart::ToolCall {
                id: "call-3".to_string(),
                name: "finish_task".to_string(),
                arguments: json!({
                    "summary": "clicked Continue then Checkout",
                    "result": {"done": true},
                }),
            },
        };
        Ok(CompletionResponse {
            parts: vec![part],
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
        })
    }
}

/// Scripted provider for the takeover test: same click-Continue /
/// click-Checkout / finish_task script as `MockProvider`, but it also
/// records every framed snapshot text the LLM is shown, so the test can
/// prove the post-resume observation carries the fresh `DomEpoch`.
struct TakeoverMockProvider {
    calls: Mutex<usize>,
    observed: Arc<Mutex<Vec<String>>>,
}

impl TakeoverMockProvider {
    fn new(observed: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            calls: Mutex::new(0),
            observed,
        }
    }
}

#[async_trait]
impl LlmProvider for TakeoverMockProvider {
    fn id(&self) -> &str {
        "mock-takeover"
    }

    fn capabilities(&self, _model_id: &str) -> ModelCapabilities {
        ModelCapabilities {
            max_context_tokens: 4096,
            supports_tools: true,
            supports_vision: false,
            supports_prompt_cache: false,
            supports_reasoning_effort: false,
            is_local: true,
        }
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        {
            let mut seen = self.observed.lock().expect("observed lock");
            for message in &req.messages {
                for part in &message.parts {
                    if let ContentPart::Text(text) = part {
                        seen.push(text.clone());
                    }
                }
            }
        }
        let mut calls = self.calls.lock().expect("mock calls lock");
        let idx = *calls;
        *calls += 1;
        let part = match idx {
            0 => ContentPart::ToolCall {
                id: "call-1".to_string(),
                name: "click".to_string(),
                arguments: json!({"node_id": 1}),
            },
            1 => ContentPart::ToolCall {
                id: "call-2".to_string(),
                name: "click".to_string(),
                arguments: json!({"node_id": 2}),
            },
            _ => ContentPart::ToolCall {
                id: "call-3".to_string(),
                name: "finish_task".to_string(),
                arguments: json!({
                    "summary": "clicked Continue then Checkout after human takeover",
                    "result": {"done": true},
                }),
            },
        };
        Ok(CompletionResponse {
            parts: vec![part],
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
        })
    }
}

fn event_label(event: &SubagentProgressEvent) -> String {
    match event {
        SubagentProgressEvent::Started { .. } => "Started".to_string(),
        SubagentProgressEvent::StepStarted { step, .. } => format!("StepStarted({step})"),
        SubagentProgressEvent::WaitingForUserApproval { step, .. } => {
            format!("WaitingForUserApproval({step})")
        }
        SubagentProgressEvent::PausedForHumanTakeover { .. } => {
            "PausedForHumanTakeover".to_string()
        }
        SubagentProgressEvent::ResumedFromHumanTakeover { .. } => {
            "ResumedFromHumanTakeover".to_string()
        }
        SubagentProgressEvent::VisionEscalation { step, .. } => {
            format!("VisionEscalation({step})")
        }
        SubagentProgressEvent::Completed { status } => format!("Completed({status:?})"),
    }
}

/// Tier 2: a peer that accepts the connection but never answers must not
/// hang the client. The bounded RPC timeout fails the call promptly, the
/// waiter is cleaned up, and the client stays usable — a timeout is not
/// a disconnect, so a second RPC times out the same way instead of
/// failing instantly as disconnected.
#[tokio::test]
async fn stalled_peer_snapshot_times_out_fast() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener addr");
    // Silent peer: accept, then hold the socket open forever without
    // reading, writing, or closing.
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept stalled peer");
        let _stream = stream;
        std::future::pending::<()>().await
    });

    let stream = TcpStream::connect(addr)
        .await
        .expect("connect stalled peer");
    let (modal_tx, _modal_rx) = mpsc::channel::<ModalPrompt>(8);
    let client = GatedTabClient::new(stream, TabId(1), modal_tx, None)
        .with_rpc_timeout(Duration::from_millis(150));

    let started = Instant::now();
    let err = client
        .snapshot(false)
        .await
        .expect_err("silent peer must time out, not answer");
    let elapsed = started.elapsed();
    assert!(
        err.contains("timed out"),
        "timeout error must say so, got: {err}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "snapshot against a stalled peer must fail fast, took {elapsed:?}"
    );

    // Second call: same prompt timeout, proving the first waiter was
    // removed and the client was not marked disconnected by the timeout.
    let started = Instant::now();
    let err = client
        .snapshot(false)
        .await
        .expect_err("second call must time out too");
    assert!(
        err.contains("timed out"),
        "second timeout error must say so, got: {err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "second snapshot must fail fast too, took {:?}",
        started.elapsed()
    );
    assert!(
        !client.is_disconnected(),
        "a timeout must not mark the client disconnected"
    );

    drop(client);
    server.abort();
}

#[tokio::test]
async fn ipc_subagent_e2e() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener addr");
    let server = tokio::spawn(mock_renderer(
        listener,
        Arc::new(Mutex::new(DomEpoch(1))),
        true,
        Arc::new(Mutex::new(DomEpoch(0))),
    ));

    let stream = TcpStream::connect(addr)
        .await
        .expect("connect mock renderer");

    // Modal approver: auto-approve the Checkout confirmation.
    let (modal_tx, mut modal_rx) = mpsc::channel::<ModalPrompt>(8);
    let approver = tokio::spawn(async move {
        let mut approved = 0;
        while let Some(prompt) = modal_rx.recv().await {
            assert!(
                prompt.request.summary.contains("Checkout"),
                "expected Checkout modal, got: {}",
                prompt.request.summary
            );
            assert!(
                prompt.responder.send(true).is_ok(),
                "modal responder closed"
            );
            approved += 1;
        }
        approved
    });

    let (push_tx, mut push_rx) = mpsc::channel::<RendererToShell>(16);
    let (progress_tx, mut progress_rx) = mpsc::channel::<SubagentProgressEvent>(64);

    let client = GatedTabClient::new(stream, TabId(1), modal_tx, Some(push_tx));

    let task = BrowserSubagentTask {
        task_id: "e2e-1".to_string(),
        goal: "Click Continue then Checkout".to_string(),
        start_url: Some("https://example.com/".to_string()),
        done_condition: "Checkout clicked".to_string(),
        allowed_domains: ["https://example.com".to_string()]
            .into_iter()
            .collect::<HashSet<String>>(),
        denied_domains: HashSet::new(),
        profile_isolation: ProfileIsolation::IsolatedEphemeral,
        max_steps: 10,
        timeout_secs: 30,
        record_keyframes: false,
    };
    let (_handoff_tx, handoff_rx) = watch::channel(HandoffState::Running);
    let mut subagent = BrowserSubagent::spawn_new(
        task,
        ai_bridge::policy::SessionPolicy::default(),
        handoff_rx,
        progress_tx,
    );

    let mut router = ModelRouter::new();
    router.register(
        ModelTier::Fast,
        ModelEndpoint {
            provider: Arc::new(MockProvider::new()),
            model_id: "mock-fast".to_string(),
            max_output_tokens: 1024,
        },
    );

    let artifact = tokio::time::timeout(Duration::from_secs(20), subagent.run(&client, &router))
        .await
        .expect("subagent run timed out");

    // Close the client so the approver task and mock server can finish.
    drop(client);
    drop(subagent);
    let approved_modals = tokio::time::timeout(Duration::from_secs(5), approver)
        .await
        .expect("approver timed out")
        .expect("approver panicked");
    server.abort();

    // --- Assertions ---
    assert_eq!(
        artifact.status,
        SubagentStatus::Succeeded,
        "artifact: {artifact:?}"
    );
    assert_eq!(
        artifact.total_steps, 2,
        "expected 2 action steps (safe click + Checkout), trace: {:?}",
        artifact.trace
    );
    assert_eq!(
        artifact.trace[0].epoch_before.0, 2,
        "step 1 must start from post-navigation epoch 2"
    );
    assert_eq!(
        artifact.trace[0].epoch_after.0, 3,
        "safe click must advance epoch 2 -> 3"
    );
    assert_eq!(
        artifact.trace[1].epoch_before.0, 3,
        "step 2 must start from epoch 3"
    );
    assert_eq!(
        artifact.trace[1].epoch_after.0, 4,
        "Checkout click must advance epoch 3 -> 4"
    );
    assert_eq!(
        approved_modals, 1,
        "exactly one Checkout modal approval expected"
    );

    // Progress events streamed in order.
    let mut labels = Vec::new();
    while let Ok(event) = progress_rx.try_recv() {
        labels.push(event_label(&event));
    }
    assert_eq!(
        labels,
        vec![
            "Started",
            "StepStarted(1)",
            "StepStarted(2)",
            "StepStarted(3)",
            "Completed(Succeeded)",
        ],
        "progress events must stream in order, got: {labels:?}"
    );

    // Unsolicited DomEpochAdvanced pushes forwarded to browser_shell.
    let mut epoch_pushes = 0;
    while let Ok(msg) = push_rx.try_recv() {
        if matches!(msg, RendererToShell::DomEpochAdvanced { .. }) {
            epoch_pushes += 1;
        }
    }
    assert_eq!(
        epoch_pushes, 2,
        "expected one DomEpochAdvanced push per performed action"
    );
}

/// Tier 2: the human-in-the-loop handoff loop. The subagent pauses as
/// soon as the user takes over, the DOM epoch moves while it is paused
/// (simulating a manual login/CAPTCHA completion), and on resume the
/// subagent resyncs to the fresh epoch and finishes — no step runs on a
/// stale snapshot, and the mock LLM's post-resume observation carries
/// the fresh epoch.
///
/// The pause may land before step 1 or after step 1 (the takeover signal
/// races the navigation RPC), so assertions are written to hold on either
/// path: the resumed epoch and the LLM's fresh-epoch observation are
/// checked, not the exact step the pause landed on. Channel
/// synchronization only — no fixed `sleep()` waits.
#[tokio::test]
async fn subagent_pauses_on_user_takeover_and_resumes_at_fresh_epoch() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener addr");
    let shared_epoch = Arc::new(Mutex::new(DomEpoch(1)));
    let server = tokio::spawn(mock_renderer(
        listener,
        Arc::clone(&shared_epoch),
        true,
        Arc::new(Mutex::new(DomEpoch(0))),
    ));

    let stream = TcpStream::connect(addr)
        .await
        .expect("connect mock renderer");

    // Modal approver: auto-approve the Checkout confirmation.
    let (modal_tx, mut modal_rx) = mpsc::channel::<ModalPrompt>(8);
    let approver = tokio::spawn(async move {
        let mut approved = 0;
        while let Some(prompt) = modal_rx.recv().await {
            assert!(
                prompt.request.summary.contains("Checkout"),
                "expected Checkout modal, got: {}",
                prompt.request.summary
            );
            assert!(
                prompt.responder.send(true).is_ok(),
                "modal responder closed"
            );
            approved += 1;
        }
        approved
    });

    let (push_tx, mut push_rx) = mpsc::channel::<RendererToShell>(16);
    let (progress_tx, mut progress_rx) = mpsc::channel::<SubagentProgressEvent>(64);

    let client = GatedTabClient::new(stream, TabId(1), modal_tx, Some(push_tx));

    let task = BrowserSubagentTask {
        task_id: "e2e-takeover".to_string(),
        goal: "Click Continue then Checkout".to_string(),
        start_url: Some("https://example.com/".to_string()),
        done_condition: "Checkout clicked".to_string(),
        allowed_domains: ["https://example.com".to_string()]
            .into_iter()
            .collect::<HashSet<String>>(),
        denied_domains: HashSet::new(),
        profile_isolation: ProfileIsolation::IsolatedEphemeral,
        max_steps: 10,
        timeout_secs: 30,
        record_keyframes: false,
    };
    let (handoff_tx, handoff_rx) = watch::channel(HandoffState::Running);
    let mut subagent = BrowserSubagent::spawn_new(
        task,
        ai_bridge::policy::SessionPolicy::default(),
        handoff_rx,
        progress_tx,
    );

    let observed = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut router = ModelRouter::new();
    router.register(
        ModelTier::Fast,
        ModelEndpoint {
            provider: Arc::new(TakeoverMockProvider::new(Arc::clone(&observed))),
            model_id: "mock-fast".to_string(),
            max_output_tokens: 1024,
        },
    );

    let run = tokio::spawn(async move { subagent.run(&client, &router).await });

    // Drive the progress stream: takeover on Started, mutate the epoch
    // while paused, resume, then wait for completion. Bounded outer
    // timeout is only a safety net so a regression hangs the test, not
    // the suite.
    let outcome = tokio::time::timeout(Duration::from_secs(20), async {
        let mut labels = Vec::new();
        let mut resumed_epoch: Option<DomEpoch> = None;
        let mut mutated_epoch: Option<DomEpoch> = None;
        let mut saw_pause = false;
        loop {
            let event = progress_rx
                .recv()
                .await
                .expect("progress channel closed before completion");
            match &event {
                SubagentProgressEvent::Started { .. } => {
                    handoff_tx
                        .send(HandoffState::UserTakenOver)
                        .expect("send takeover");
                }
                SubagentProgressEvent::PausedForHumanTakeover { .. } => {
                    saw_pause = true;
                    // Human acts in the live tab while the agent is paused.
                    let fresh = {
                        let mut guard = shared_epoch.lock().expect("epoch lock");
                        *guard = DomEpoch(guard.0 + 10);
                        *guard
                    };
                    mutated_epoch = Some(fresh);
                    handoff_tx.send(HandoffState::Running).expect("send resume");
                }
                SubagentProgressEvent::ResumedFromHumanTakeover { new_epoch } => {
                    resumed_epoch = Some(*new_epoch);
                }
                SubagentProgressEvent::Completed { status } => {
                    labels.push(event_label(&event));
                    assert_eq!(
                        *status,
                        SubagentStatus::Succeeded,
                        "subagent must succeed after resume, labels: {labels:?}"
                    );
                    break;
                }
                _ => {}
            }
            labels.push(event_label(&event));
        }
        (labels, saw_pause, mutated_epoch, resumed_epoch)
    })
    .await
    .expect("takeover test timed out");
    let (labels, saw_pause, mutated_epoch, resumed_epoch) = outcome;

    let artifact = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("subagent run task timed out")
        .expect("subagent run task panicked");

    // The client moved into the run task is dropped with it, closing the
    // modal channel so the approver task can finish.
    let approved_modals = tokio::time::timeout(Duration::from_secs(5), approver)
        .await
        .expect("approver timed out")
        .expect("approver panicked");
    server.abort();

    // --- Assertions ---
    assert!(
        saw_pause,
        "expected a PausedForHumanTakeover event, labels: {labels:?}"
    );
    assert!(
        labels.contains(&"PausedForHumanTakeover".to_string()),
        "progress must include the pause, got: {labels:?}"
    );
    let mutated = mutated_epoch.expect("epoch must have been mutated while paused");
    assert_eq!(
        resumed_epoch,
        Some(mutated),
        "resume must resync to the mutated epoch, labels: {labels:?}"
    );
    assert_eq!(
        artifact.status,
        SubagentStatus::Succeeded,
        "artifact: {artifact:?}"
    );
    assert_eq!(
        artifact.total_steps, 2,
        "expected 2 action steps (safe click + Checkout), trace: {:?}",
        artifact.trace
    );
    // The first step executed after the resume must start from the fresh
    // epoch, whichever step the pause landed on.
    assert!(
        artifact
            .trace
            .iter()
            .any(|entry| entry.epoch_before == mutated),
        "a post-resume step must start from the fresh epoch {mutated:?}, trace: {:?}",
        artifact.trace
    );
    assert_eq!(
        approved_modals, 1,
        "exactly one Checkout modal approval expected"
    );

    // The mock LLM's post-resume observation must carry the fresh epoch.
    let observed = observed.lock().expect("observed lock");
    let fresh_marker = format!("epoch={}", mutated.0);
    assert!(
        observed.iter().any(|text| text.contains(&fresh_marker)),
        "LLM must observe the fresh epoch {fresh_marker}, saw {} observations",
        observed.len()
    );

    // Unsolicited DomEpochAdvanced pushes forwarded to browser_shell.
    let mut epoch_pushes = 0;
    while let Ok(msg) = push_rx.try_recv() {
        if matches!(msg, RendererToShell::DomEpochAdvanced { .. }) {
            epoch_pushes += 1;
        }
    }
    assert_eq!(
        epoch_pushes, 2,
        "expected one DomEpochAdvanced push per performed action"
    );
}

/// Fast-tier provider for the stuck-loop test: always clicks node 1.
struct StuckFastProvider;

#[async_trait]
impl LlmProvider for StuckFastProvider {
    fn id(&self) -> &str {
        "mock-stuck-fast"
    }

    fn capabilities(&self, _model_id: &str) -> ModelCapabilities {
        ModelCapabilities {
            max_context_tokens: 4096,
            supports_tools: true,
            supports_vision: false,
            supports_prompt_cache: false,
            supports_reasoning_effort: false,
            is_local: true,
        }
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        Ok(CompletionResponse {
            parts: vec![ContentPart::ToolCall {
                id: "stuck-call".to_string(),
                name: "click".to_string(),
                arguments: json!({"node_id": 1}),
            }],
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
        })
    }
}

/// Vision-tier provider for the stuck-loop test: records, per call,
/// whether the incoming request carried a `ContentPart::ImagePng`, then
/// also clicks node 1 — so the test can prove the escalated step really
/// observed a viewport screenshot.
struct StuckVisionProvider {
    saw_image: Arc<Mutex<Vec<bool>>>,
}

impl StuckVisionProvider {
    fn new(saw_image: Arc<Mutex<Vec<bool>>>) -> Self {
        Self { saw_image }
    }
}

#[async_trait]
impl LlmProvider for StuckVisionProvider {
    fn id(&self) -> &str {
        "mock-stuck-vision"
    }

    fn capabilities(&self, _model_id: &str) -> ModelCapabilities {
        ModelCapabilities {
            max_context_tokens: 4096,
            supports_tools: true,
            supports_vision: true,
            supports_prompt_cache: false,
            supports_reasoning_effort: false,
            is_local: true,
        }
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let has_image = req.messages.iter().any(|message| {
            message
                .parts
                .iter()
                .any(|part| matches!(part, ContentPart::ImagePng { .. }))
        });
        self.saw_image
            .lock()
            .expect("saw_image lock")
            .push(has_image);
        Ok(CompletionResponse {
            parts: vec![ContentPart::ToolCall {
                id: "stuck-vision-call".to_string(),
                name: "click".to_string(),
                arguments: json!({"node_id": 1}),
            }],
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
        })
    }
}

/// Tier 2: the Vision Escalation / stuck-loop circuit breaker. The mock
/// renderer never mutates the DOM, so every click leaves `DomEpoch`
/// unchanged: after 2 unchanged epochs the subagent must escalate to the
/// Vision tier (step 3, with a screenshot attached), and after 4
/// unchanged epochs it must stop cleanly with `NeedsHumanIntervention`
/// instead of looping to `max_steps`.
#[tokio::test]
async fn subagent_escalates_to_vision_on_stuck_epoch_and_aborts_if_still_stuck() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener addr");
    // Broken control: actions return Ok but never advance the epoch.
    let server = tokio::spawn(mock_renderer(
        listener,
        Arc::new(Mutex::new(DomEpoch(1))),
        false,
        Arc::new(Mutex::new(DomEpoch(0))),
    ));

    let stream = TcpStream::connect(addr)
        .await
        .expect("connect mock renderer");

    // No modal can fire (node 1 is the safe button), but the client
    // still needs the modal channel.
    let (modal_tx, _modal_rx) = mpsc::channel::<ModalPrompt>(8);
    let (progress_tx, mut progress_rx) = mpsc::channel::<SubagentProgressEvent>(64);

    let client = GatedTabClient::new(stream, TabId(1), modal_tx, None);

    let task = BrowserSubagentTask {
        task_id: "e2e-stuck".to_string(),
        goal: "Click the broken Continue button".to_string(),
        start_url: Some("https://example.com/".to_string()),
        done_condition: "Continue clicked".to_string(),
        allowed_domains: ["https://example.com".to_string()]
            .into_iter()
            .collect::<HashSet<String>>(),
        denied_domains: HashSet::new(),
        profile_isolation: ProfileIsolation::IsolatedEphemeral,
        max_steps: 10,
        timeout_secs: 30,
        record_keyframes: false,
    };
    let (_handoff_tx, handoff_rx) = watch::channel(HandoffState::Running);
    let mut subagent = BrowserSubagent::spawn_new(
        task,
        ai_bridge::policy::SessionPolicy::default(),
        handoff_rx,
        progress_tx,
    );

    let saw_image = Arc::new(Mutex::new(Vec::<bool>::new()));
    let mut router = ModelRouter::new();
    router.register(
        ModelTier::Fast,
        ModelEndpoint {
            provider: Arc::new(StuckFastProvider),
            model_id: "mock-stuck-fast".to_string(),
            max_output_tokens: 1024,
        },
    );
    router.register(
        ModelTier::Vision,
        ModelEndpoint {
            provider: Arc::new(StuckVisionProvider::new(Arc::clone(&saw_image))),
            model_id: "mock-stuck-vision".to_string(),
            max_output_tokens: 1024,
        },
    );

    let artifact = tokio::time::timeout(Duration::from_secs(20), subagent.run(&client, &router))
        .await
        .expect("subagent run timed out");

    drop(client);
    drop(subagent);
    server.abort();

    // --- Assertions ---
    assert_eq!(
        artifact.status,
        SubagentStatus::NeedsHumanIntervention,
        "stuck subagent must stop with NeedsHumanIntervention, artifact: {artifact:?}"
    );
    assert_eq!(
        artifact.total_steps, 4,
        "must stop after 4 unchanged epochs, trace: {:?}",
        artifact.trace
    );
    assert!(
        artifact.total_steps < 10,
        "must abort before max_steps (10), ran {} steps",
        artifact.total_steps
    );
    // Every step left the epoch unchanged (post-navigation epoch 2).
    assert!(
        artifact
            .trace
            .iter()
            .all(|entry| entry.epoch_after == entry.epoch_before
                && entry.epoch_before == DomEpoch(2)),
        "every step must leave epoch 2 unchanged, trace: {:?}",
        artifact.trace
    );

    // Progress events streamed in order.
    let mut labels = Vec::new();
    let mut step_tiers: Vec<(u32, ModelTier)> = Vec::new();
    while let Ok(event) = progress_rx.try_recv() {
        if let SubagentProgressEvent::StepStarted { step, tier, .. } = &event {
            step_tiers.push((*step, *tier));
        }
        labels.push(event_label(&event));
    }
    assert_eq!(
        labels,
        vec![
            "Started",
            "StepStarted(1)",
            "StepStarted(2)",
            "VisionEscalation(2)",
            "StepStarted(3)",
            "StepStarted(4)",
            "Completed(NeedsHumanIntervention)",
        ],
        "progress events must stream in order, got: {labels:?}"
    );
    assert_eq!(
        step_tiers,
        vec![
            (1, ModelTier::Fast),
            (2, ModelTier::Fast),
            (3, ModelTier::Vision),
            (4, ModelTier::Fast),
        ],
        "step 3 must run on the Vision tier after escalation, got: {step_tiers:?}"
    );

    // The Vision provider must have been called exactly once (step 3),
    // and that call must have carried a viewport screenshot.
    let saw_image = saw_image.lock().expect("saw_image lock");
    assert_eq!(
        saw_image.len(),
        1,
        "Vision provider must be called exactly once, got {} calls",
        saw_image.len()
    );
    assert!(
        saw_image[0],
        "Vision call on step 3 must carry a ContentPart::ImagePng"
    );
}

/// Recording provider for the diff test: records, per LLM call, every
/// framed observation text the subagent shows the model, so the test
/// can prove step 1 carries a full snapshot, step 2 carries a framed
/// diff, and step 3 — after the ring evicts the last-observed epoch —
/// falls back to a full snapshot again.
///
/// Script: call 0 clicks Continue (node 1); call 1 advances the mock
/// ring's eviction floor past epoch 3 (modelling ring eviction) and
/// clicks Checkout (node 2); call 2+ finishes the task.
struct DiffRecordingProvider {
    calls: Mutex<usize>,
    observed: Arc<Mutex<Vec<Vec<String>>>>,
    diff_floor: Arc<Mutex<DomEpoch>>,
}

impl DiffRecordingProvider {
    fn new(observed: Arc<Mutex<Vec<Vec<String>>>>, diff_floor: Arc<Mutex<DomEpoch>>) -> Self {
        Self {
            calls: Mutex::new(0),
            observed,
            diff_floor,
        }
    }
}

#[async_trait]
impl LlmProvider for DiffRecordingProvider {
    fn id(&self) -> &str {
        "mock-diff"
    }

    fn capabilities(&self, _model_id: &str) -> ModelCapabilities {
        ModelCapabilities {
            max_context_tokens: 4096,
            supports_tools: true,
            supports_vision: false,
            supports_prompt_cache: false,
            supports_reasoning_effort: false,
            is_local: true,
        }
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let mut calls = self.calls.lock().expect("mock calls lock");
        let idx = *calls;
        *calls += 1;
        {
            let mut seen = self.observed.lock().expect("observed lock");
            let mut texts = Vec::new();
            for message in &req.messages {
                for part in &message.parts {
                    if let ContentPart::Text(text) = part {
                        texts.push(text.clone());
                    }
                }
            }
            seen.push(texts);
        }
        let part = match idx {
            0 => ContentPart::ToolCall {
                id: "diff-call-1".to_string(),
                name: "click".to_string(),
                arguments: json!({"node_id": 1}),
            },
            1 => {
                // Evict epoch 3 from the mock ring before the next step,
                // so step 3's diff_since(3) expires and must fall back.
                *self.diff_floor.lock().expect("diff floor lock") = DomEpoch(4);
                ContentPart::ToolCall {
                    id: "diff-call-2".to_string(),
                    name: "click".to_string(),
                    arguments: json!({"node_id": 2}),
                }
            }
            _ => ContentPart::ToolCall {
                id: "diff-call-3".to_string(),
                name: "finish_task".to_string(),
                arguments: json!({
                    "summary": "clicked Continue then Checkout with diff observations",
                    "result": {"done": true},
                }),
            },
        };
        Ok(CompletionResponse {
            parts: vec![part],
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
        })
    }
}

/// Tier 2: delta observations end-to-end. The client answers
/// `diff_since` with a compact diff for a recent epoch and
/// `DiffError::EpochExpired` for an evicted one, and the subagent
/// frames a full snapshot on step 1, a framed diff on step 2 (same
/// URL, changed epoch), and a full snapshot again on step 3 once the
/// ring has evicted the last-observed epoch.
#[tokio::test]
async fn subagent_uses_semantic_diff_after_first_step_and_falls_back_on_expired_epoch() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener addr");
    let diff_floor = Arc::new(Mutex::new(DomEpoch(0)));
    let server = tokio::spawn(mock_renderer(
        listener,
        Arc::new(Mutex::new(DomEpoch(1))),
        true,
        Arc::clone(&diff_floor),
    ));

    let stream = TcpStream::connect(addr)
        .await
        .expect("connect mock renderer");

    // Modal approver: auto-approve the Checkout confirmation.
    let (modal_tx, mut modal_rx) = mpsc::channel::<ModalPrompt>(8);
    let approver = tokio::spawn(async move {
        let mut approved = 0;
        while let Some(prompt) = modal_rx.recv().await {
            assert!(
                prompt.request.summary.contains("Checkout"),
                "expected Checkout modal, got: {}",
                prompt.request.summary
            );
            assert!(
                prompt.responder.send(true).is_ok(),
                "modal responder closed"
            );
            approved += 1;
        }
        approved
    });

    let (progress_tx, _progress_rx) = mpsc::channel::<SubagentProgressEvent>(64);
    let client = GatedTabClient::new(stream, TabId(1), modal_tx, None);

    let task = BrowserSubagentTask {
        task_id: "e2e-diff".to_string(),
        goal: "Click Continue then Checkout".to_string(),
        start_url: Some("https://example.com/".to_string()),
        done_condition: "Checkout clicked".to_string(),
        allowed_domains: ["https://example.com".to_string()]
            .into_iter()
            .collect::<HashSet<String>>(),
        denied_domains: HashSet::new(),
        profile_isolation: ProfileIsolation::IsolatedEphemeral,
        max_steps: 10,
        timeout_secs: 30,
        record_keyframes: false,
    };
    let (_handoff_tx, handoff_rx) = watch::channel(HandoffState::Running);
    let mut subagent = BrowserSubagent::spawn_new(
        task,
        ai_bridge::policy::SessionPolicy::default(),
        handoff_rx,
        progress_tx,
    );

    let observed = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let mut router = ModelRouter::new();
    router.register(
        ModelTier::Fast,
        ModelEndpoint {
            provider: Arc::new(DiffRecordingProvider::new(
                Arc::clone(&observed),
                Arc::clone(&diff_floor),
            )),
            model_id: "mock-fast".to_string(),
            max_output_tokens: 1024,
        },
    );

    let artifact = tokio::time::timeout(Duration::from_secs(20), subagent.run(&client, &router))
        .await
        .expect("subagent run timed out");

    // --- Direct diff_since checks on the same client (post-run epoch 4) ---
    let expired = client
        .diff_since(
            ipc_proto::types::SnapshotEpochs {
                dom: DomEpoch(0),
                layout: LayoutPaintEpoch(0),
            },
            NavigationId(1),
        )
        .await
        .expect("diff_since RPC must answer");
    assert!(
        matches!(
            expired.0,
            Err(ipc_proto::messages::DiffError::EpochExpired { .. })
        ),
        "diff_since(DomEpoch(0)) must return EpochExpired, got: {expired:?}"
    );
    let fresh = client
        .diff_since(
            ipc_proto::types::SnapshotEpochs {
                dom: DomEpoch(4),
                layout: LayoutPaintEpoch(4),
            },
            NavigationId(1),
        )
        .await
        .expect("diff_since RPC must answer");
    assert_eq!(fresh.1.dom, DomEpoch(4));
    let diff = fresh.0.expect("recent epoch must return Ok(diff)");
    assert_eq!(diff.base_epoch, DomEpoch(4));
    assert_eq!(diff.new_epoch, DomEpoch(4));
    assert!(
        !diff.updated.is_empty(),
        "recent diff must carry the updated node, got: {diff:?}"
    );

    drop(client);
    drop(subagent);
    let approved_modals = tokio::time::timeout(Duration::from_secs(5), approver)
        .await
        .expect("approver timed out")
        .expect("approver panicked");
    server.abort();

    // --- Assertions ---
    assert_eq!(
        artifact.status,
        SubagentStatus::Succeeded,
        "artifact: {artifact:?}"
    );
    assert_eq!(artifact.total_steps, 2, "trace: {:?}", artifact.trace);
    assert_eq!(
        approved_modals, 1,
        "exactly one Checkout modal approval expected"
    );

    let observed = observed.lock().expect("observed lock");
    assert_eq!(
        observed.len(),
        3,
        "expected 3 LLM calls (2 clicks + finish), got {}",
        observed.len()
    );
    // Each call's request carries the full history, so the newest
    // observation is the last Text part of that call.
    let latest = |call: usize| -> &str {
        observed[call]
            .last()
            .expect("each call must carry at least one Text part")
    };
    // Step 1: full snapshot of the post-navigation epoch 2.
    assert!(
        latest(0).contains("epoch=2"),
        "step 1 must observe a full snapshot with epoch=2, saw: {}",
        latest(0)
    );
    assert!(
        !latest(0).contains("diff base_epoch="),
        "step 1 must not carry a diff, saw: {}",
        latest(0)
    );
    // Step 2: framed diff since epoch 2, same URL.
    assert!(
        latest(1).contains("diff base_epoch=2"),
        "step 2 must observe a framed diff with base_epoch=2, saw: {}",
        latest(1)
    );
    // Step 3: the ring evicted epoch 3, so the subagent falls back to a
    // full snapshot of epoch 4.
    assert!(
        latest(2).contains("epoch=4"),
        "step 3 must fall back to a full snapshot with epoch=4, saw: {}",
        latest(2)
    );
    assert!(
        !latest(2).contains("diff base_epoch="),
        "step 3 must not carry a diff after expiry, saw: {}",
        latest(2)
    );
}

/// Scripted provider for the trimmed-snapshot test: clicks Continue
/// (node 1) on calls 0..=4 so the epoch advances by exactly one per
/// step and every `diff_since` succeeds, then finishes on call 5.
/// Records every framed observation text the LLM is shown.
struct TrimRecordingProvider {
    calls: Mutex<usize>,
    observed: Arc<Mutex<Vec<Vec<String>>>>,
}

impl TrimRecordingProvider {
    fn new(observed: Arc<Mutex<Vec<Vec<String>>>>) -> Self {
        Self {
            calls: Mutex::new(0),
            observed,
        }
    }
}

#[async_trait]
impl LlmProvider for TrimRecordingProvider {
    fn id(&self) -> &str {
        "mock-trim"
    }

    fn capabilities(&self, _model_id: &str) -> ModelCapabilities {
        ModelCapabilities {
            max_context_tokens: 4096,
            supports_tools: true,
            supports_vision: false,
            supports_prompt_cache: false,
            supports_reasoning_effort: false,
            is_local: true,
        }
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let mut calls = self.calls.lock().expect("mock calls lock");
        let idx = *calls;
        *calls += 1;
        {
            let mut seen = self.observed.lock().expect("observed lock");
            let mut texts = Vec::new();
            for message in &req.messages {
                for part in &message.parts {
                    if let ContentPart::Text(text) = part {
                        texts.push(text.clone());
                    }
                }
            }
            seen.push(texts);
        }
        let part = if idx < 5 {
            ContentPart::ToolCall {
                id: format!("trim-call-{}", idx + 1),
                name: "click".to_string(),
                arguments: json!({"node_id": 1}),
            }
        } else {
            ContentPart::ToolCall {
                id: "trim-call-finish".to_string(),
                name: "finish_task".to_string(),
                arguments: json!({
                    "summary": "clicked Continue five times; snapshot fallback observed",
                    "result": {"done": true},
                }),
            }
        };
        Ok(CompletionResponse {
            parts: vec![part],
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
        })
    }
}

/// Tier 2 (Review 1/3 on PR #4, corrected in Review 2/3): a diff
/// chain whose reference snapshot would be trimmed out of the
/// 12-message history window must fall back to a full snapshot IN
/// THE SAME TURN — not one turn late. The ring never evicts anything
/// here (diff_floor stays 0), so the trim is the only possible
/// fallback trigger. History grows by three messages per step
/// (observation + assistant call + tool result), so the step-1
/// snapshot would be trimmed by step 5's own push+trim: step 5 must
/// observe a full snapshot (epoch 6) in that same turn, and step 6
/// diffs again off the fresh step-5 snapshot (base_epoch=6).
#[tokio::test]
async fn subagent_falls_back_to_full_snapshot_after_reference_snapshot_trimmed() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener addr");
    let diff_floor = Arc::new(Mutex::new(DomEpoch(0)));
    let server = tokio::spawn(mock_renderer(
        listener,
        Arc::new(Mutex::new(DomEpoch(1))),
        true,
        Arc::clone(&diff_floor),
    ));

    let stream = TcpStream::connect(addr)
        .await
        .expect("connect mock renderer");

    // No modal is expected: only Continue (node 1) is ever clicked.
    let (modal_tx, mut modal_rx) = mpsc::channel::<ModalPrompt>(8);

    let (progress_tx, _progress_rx) = mpsc::channel::<SubagentProgressEvent>(64);
    let client = GatedTabClient::new(stream, TabId(1), modal_tx, None);

    let task = BrowserSubagentTask {
        task_id: "e2e-trim".to_string(),
        goal: "Click Continue five times".to_string(),
        start_url: Some("https://example.com/".to_string()),
        done_condition: "Continue clicked five times".to_string(),
        allowed_domains: ["https://example.com".to_string()]
            .into_iter()
            .collect::<HashSet<String>>(),
        denied_domains: HashSet::new(),
        profile_isolation: ProfileIsolation::IsolatedEphemeral,
        max_steps: 10,
        timeout_secs: 30,
        record_keyframes: false,
    };
    let (_handoff_tx, handoff_rx) = watch::channel(HandoffState::Running);
    let mut subagent = BrowserSubagent::spawn_new(
        task,
        ai_bridge::policy::SessionPolicy::default(),
        handoff_rx,
        progress_tx,
    );

    let observed = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let mut router = ModelRouter::new();
    router.register(
        ModelTier::Fast,
        ModelEndpoint {
            provider: Arc::new(TrimRecordingProvider::new(Arc::clone(&observed))),
            model_id: "mock-fast".to_string(),
            max_output_tokens: 1024,
        },
    );

    let artifact = tokio::time::timeout(Duration::from_secs(20), subagent.run(&client, &router))
        .await
        .expect("subagent run timed out");

    drop(client);
    drop(subagent);
    server.abort();

    // --- Assertions ---
    assert_eq!(
        artifact.status,
        SubagentStatus::Succeeded,
        "artifact: {artifact:?}"
    );
    assert_eq!(artifact.total_steps, 5, "trace: {:?}", artifact.trace);
    // (5 browser actions; the 6th step's finish_task adds no trace
    // entry, same as the existing diff test's total_steps of 2 for
    // 2 clicks + finish.)
    assert!(
        modal_rx.try_recv().is_err(),
        "no modal prompt expected for Continue clicks"
    );

    let observed = observed.lock().expect("observed lock");
    assert_eq!(
        observed.len(),
        6,
        "expected 6 LLM calls (5 clicks + finish), got {}",
        observed.len()
    );
    // Each call's request carries the full history, so the newest
    // observation is the last Text part of that call.
    let latest = |call: usize| -> &str {
        observed[call]
            .last()
            .expect("each call must carry at least one Text part")
    };
    // Step 1: full snapshot of the post-navigation epoch 2.
    assert!(
        latest(0).contains("epoch=2"),
        "step 1 must observe a full snapshot with epoch=2, saw: {}",
        latest(0)
    );
    assert!(
        !latest(0).contains("diff base_epoch="),
        "step 1 must not carry a diff, saw: {}",
        latest(0)
    );
    // Steps 2–4: framed diffs, one epoch behind each time.
    for call in 1..=3 {
        assert!(
            latest(call).contains(&format!("diff base_epoch={}", call + 1)),
            "step {} must observe a framed diff with base_epoch={}, saw: {}",
            call + 1,
            call + 1,
            latest(call)
        );
    }
    // Step 5: the step-1 snapshot would be trimmed out of the
    // 12-message window by this step's own push+trim, so the
    // subagent must fall back to a full snapshot (epoch 6) in the
    // same turn instead of sending a diff whose base is about to
    // disappear.
    assert!(
        latest(4).contains("epoch=6"),
        "step 5 must fall back to a full snapshot with epoch=6, saw: {}",
        latest(4)
    );
    assert!(
        !latest(4).contains("diff base_epoch="),
        "step 5 must not carry a diff when its reference snapshot is trimmed this turn, saw: {}",
        latest(4)
    );
    // Step 6: diffs again, now off the fresh step-5 snapshot.
    assert!(
        latest(5).contains("diff base_epoch=6"),
        "step 6 must observe a framed diff with base_epoch=6 off the step-5 snapshot, saw: {}",
        latest(5)
    );
    // And the reference snapshot itself must actually be gone from
    // the history the model sees on step 5 — not merely unused.
    assert!(
        !observed[4].iter().any(|text| text.contains("epoch=2 url=")),
        "the step-1 snapshot (epoch=2) must have been trimmed from the history by step 5"
    );
}

/// Tier2 #142: a peer sending malformed IPC bytes disconnects only
/// its own client (pending RPC fails, no hang); a second tab client
/// against a healthy mock renderer keeps working.
#[tokio::test]
async fn malformed_ipc_disconnects_only_that_tab() {
    use tokio::io::AsyncWriteExt;
    // Tab A: garbage peer.
    let listener_a = TcpListener::bind("127.0.0.1:0").await.expect("bind A");
    let addr_a = listener_a.local_addr().expect("addr A");
    let garbage = tokio::spawn(async move {
        let (mut stream, _) = listener_a.accept().await.expect("accept A");
        // Synchronize with the pending RPC: read the request frame
        // first, then answer with malformed bytes so the pending
        // waiter drain is genuinely exercised.
        let _req: IpcEnvelope<ShellToRenderer> =
            read_frame(&mut stream).await.expect("read request frame");
        let _ = stream.write_all(b"\xff\xff\xff\xffnot-a-frame").await;
        let _ = stream.flush().await;
        std::future::pending::<()>().await
    });
    let stream_a = TcpStream::connect(addr_a).await.expect("connect A");
    let (modal_tx_a, _rx_a) = mpsc::channel::<ModalPrompt>(8);
    let client_a = GatedTabClient::new(stream_a, TabId(1), modal_tx_a, None)
        .with_rpc_timeout(Duration::from_secs(2));

    // Tab B: healthy mock.
    let listener_b = TcpListener::bind("127.0.0.1:0").await.expect("bind B");
    let addr_b = listener_b.local_addr().expect("addr B");
    let server_b = tokio::spawn(mock_renderer(
        listener_b,
        Arc::new(Mutex::new(DomEpoch(3))),
        true,
        Arc::new(Mutex::new(DomEpoch(0))),
    ));
    let stream_b = TcpStream::connect(addr_b).await.expect("connect B");
    let (modal_tx_b, _rx_b) = mpsc::channel::<ModalPrompt>(8);
    let client_b = GatedTabClient::new(stream_b, TabId(2), modal_tx_b, None);

    let started = Instant::now();
    let err = tokio::time::timeout(Duration::from_secs(5), client_a.snapshot(false))
        .await
        .expect("malformed peer must not hang the client")
        .expect_err("malformed peer snapshot must fail");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "fail fast: {err}"
    );
    assert!(client_a.is_disconnected(), "garbage peer disconnects tab A");

    assert!(!client_b.is_disconnected());
    let snap_b = client_b.snapshot(false).await.expect("tab B snapshot");
    assert_eq!(snap_b.epoch, DomEpoch(3));

    drop(client_a);
    drop(client_b);
    garbage.abort();
    server_b.abort();
}
