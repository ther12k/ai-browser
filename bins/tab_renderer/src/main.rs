mod raster;

use std::env;
use std::path::PathBuf;

use compositor::shm::ShmFrameStore;
use dom_css::Document;
use ipc_proto::framing::{read_frame, write_frame};
use ipc_proto::messages::{
    ActionError, ActionOutcome, AgentAction, IpcEnvelope, RendererToShell, ShellToRenderer,
};
use ipc_proto::types::{AgentNodeId, DomEpoch, Rect, RequestId, SemanticRole, TabId, TaintedText};
use js_runtime::{JsRuntime, SyntheticEvent};
use layout::diff_ring::SemanticHistory;
use layout::paint_order::{build_paint_list, hit_test_point, LayoutTree};
use layout::semantic_extractor::{ExtractOptions, SemanticExtractor};
use layout::taint_filter::TaintFilterConfig;
use net::TabNetworkClient;
use tokio::net::TcpStream;

struct RendererState {
    tab_id: TabId,
    net: TabNetworkClient,
    doc: Document,
    layout_tree: LayoutTree,
    extractor: SemanticExtractor,
    history: SemanticHistory,
    js: JsRuntime,
    shm: ShmFrameStore,
    viewport: Rect,
    scroll_offset: (f32, f32),
    epoch: DomEpoch,
}

/// Resolve a clicked `href` against the current document URL. Only
/// http/https destinations are navigable; anything else (mailto:,
/// javascript:, unparseable) yields `None` and the click stays local.
fn resolve_href(base_url: &str, href: &str) -> Option<String> {
    let base = url::Url::parse(base_url).ok()?;
    let joined = base.join(href).ok()?;
    if matches!(joined.scheme(), "http" | "https") {
        Some(joined.to_string())
    } else {
        None
    }
}

impl RendererState {
    fn new(tab_id: TabId, shm_dir: PathBuf) -> Self {
        let viewport = Rect { x: 0.0, y: 0.0, width: 920.0, height: 760.0 };
        let doc = Document::parse_simple_html(
            "about:blank",
            "<html><head><title>New Tab</title></head><body><h1>AI-Native Browser</h1></body></html>",
        );
        let layout_tree = SemanticExtractor::layout_document(&doc, viewport);
        let extractor = SemanticExtractor::new(TaintFilterConfig::default());
        let mut history = SemanticHistory::new(32);
        let initial_snap = extractor.extract(
            &layout_tree,
            DomEpoch(1),
            doc.url.clone(),
            &doc.title,
            viewport,
            (0.0, 0.0),
            ExtractOptions { viewport_only: false, max_nodes: 512 },
        );
        history.commit(initial_snap);

        Self {
            tab_id,
            net: TabNetworkClient::new("AiBrowser/0.1 (Rust; SandboxedRenderer)").unwrap(),
            doc,
            layout_tree,
            extractor,
            history,
            js: JsRuntime::new(100_000),
            shm: ShmFrameStore::new(shm_dir).expect("failed to init shm frame store"),
            viewport,
            scroll_offset: (0.0, 0.0),
            epoch: DomEpoch(1),
        }
    }

    fn relayout_and_commit(&mut self) -> (DomEpoch, bool) {
        self.epoch = DomEpoch(self.epoch.0 + 1);
        self.layout_tree = SemanticExtractor::layout_document(&self.doc, self.viewport);
        let snap = self.extractor.extract(
            &self.layout_tree,
            self.epoch,
            self.doc.url.clone(),
            &self.doc.title,
            self.viewport,
            self.scroll_offset,
            ExtractOptions { viewport_only: false, max_nodes: 512 },
        );
        let report = self.history.commit(snap);
        (report.epoch, report.interactive_nodes_changed)
    }

    /// Reusable navigation flow shared by `ShellToRenderer::Navigate`
    /// and link-click navigation: fetch -> parse -> reset JS state ->
    /// eval inline scripts -> relayout -> NavigationCommitted +
    /// FramePresented. `response_id` is `Some(req_id)` for a direct
    /// Navigate RPC (NavigationCommitted is the RPC response) and
    /// `None` when navigation is a push triggered by a click (the RPC
    /// response is the ActionResult sent by the caller). Returns the
    /// new epoch, or `None` when the fetch failed (document unchanged).
    async fn navigate_to(
        &mut self,
        stream: &mut TcpStream,
        url: &str,
        response_id: Option<RequestId>,
    ) -> Option<DomEpoch> {
        let resp = self.net.fetch_document(url).await.ok()?;
        if let Some(preview) = resp.json_api_preview {
            let _ = write_frame(
                stream,
                &IpcEnvelope {
                    tab_id: self.tab_id,
                    request_id: None,
                    payload: RendererToShell::StructuredApiIntercepted {
                        url: resp.final_url.clone(),
                        status: resp.status,
                        body_preview: preview,
                    },
                },
            )
            .await;
        }
        self.doc = Document::parse_simple_html(resp.final_url.clone(), &resp.body);
        // Fresh document, fresh JS state: no globals from the
        // previous page may leak across this navigation.
        self.js.reset_for_navigation();
        // Inline <script> execution inside the sandboxed JS
        // runtime. A broken or hostile page script must never
        // crash the renderer: log and ignore its error.
        let scripts = std::mem::take(&mut self.doc.scripts);
        for script in &scripts {
            if let Err(err) = self.js.eval_script(&mut self.doc, script) {
                tracing::warn!(%err, "inline script failed; ignoring");
            }
        }
        let (new_epoch, _) = self.relayout_and_commit();
        let _ = write_frame(
            stream,
            &IpcEnvelope {
                tab_id: self.tab_id,
                request_id: response_id,
                payload: RendererToShell::NavigationCommitted {
                    url: resp.final_url,
                    title: TaintedText::from_untrusted(self.doc.title.clone()),
                    epoch: new_epoch,
                },
            },
        )
        .await;
        self.push_frame_presented(stream, new_epoch).await;
        Some(new_epoch)
    }

    /// Best-effort FramePresented push for the current layout epoch.
    async fn push_frame_presented(&self, stream: &mut TcpStream, epoch: DomEpoch) {
        if let Some(frame) = self.rasterize_to_shm() {
            let _ = write_frame(
                stream,
                &IpcEnvelope {
                    tab_id: self.tab_id,
                    request_id: None,
                    payload: RendererToShell::FramePresented { frame, epoch },
                },
            )
            .await;
        }
    }

    /// Best-effort DomEpochAdvanced push (unsolicited, e.g. after a
    /// human pointer click mutates the DOM).
    async fn push_epoch_advanced(&self, stream: &mut TcpStream, new_epoch: DomEpoch) {
        let _ = write_frame(
            stream,
            &IpcEnvelope {
                tab_id: self.tab_id,
                request_id: None,
                payload: RendererToShell::DomEpochAdvanced {
                    new_epoch,
                    interactive_nodes_changed: true,
                },
            },
        )
        .await;
    }

    /// Paint-order software rasterizer emitting a real RGBA frame into
    /// shared memory: white clear, then each visible box back-to-front
    /// with its effective background colour (see `raster::rasterize_layout`).
    fn rasterize_to_shm(&self) -> Option<ipc_proto::types::ShmFrameDescriptor> {
        let (w, h, rgba) =
            raster::rasterize_layout(&self.layout_tree, self.viewport, self.scroll_offset);
        let key = format!("tab_{}_epoch_{}", self.tab_id.0, self.epoch.0);
        self.shm.write_rgba_frame(&key, w, h, &rgba).ok()
    }

    async fn execute_action(
        &mut self,
        stream: &mut TcpStream,
        expected_epoch: DomEpoch,
        action: AgentAction,
    ) -> Result<ActionOutcome, ActionError> {
        if expected_epoch != self.epoch {
            return Err(ActionError::StaleEpoch {
                expected: expected_epoch,
                actual: self.epoch,
            });
        }

        if let AgentAction::ScrollBy { delta_x, delta_y } = action {
            self.scroll_offset.0 = (self.scroll_offset.0 + delta_x).max(0.0);
            self.scroll_offset.1 = (self.scroll_offset.1 + delta_y).max(0.0);
            let (new_epoch, _) = self.relayout_and_commit();
            return Ok(ActionOutcome {
                new_epoch,
                triggered_navigation: false,
                focused_node: None,
            });
        }

        let target_id = match &action {
            AgentAction::Click { node_id, .. }
            | AgentAction::TypeText { node_id, .. }
            | AgentAction::SelectOption { node_id, .. }
            | AgentAction::ScrollToNode { node_id }
            | AgentAction::Focus { node_id } => *node_id,
            AgentAction::ScrollBy { .. } => unreachable!(),
        };

        let dom_id = self
            .doc
            .lookup_agent_node(target_id)
            .ok_or(ActionError::NodeNotFound(target_id))?;

        // Independent defense-in-depth inside tab_renderer: never mutate password fields.
        if matches!(
            self.doc.get(dom_id).role,
            Some(SemanticRole::TextInput { is_password: true })
        ) {
            return Err(ActionError::SensitiveFieldBlocked(target_id));
        }

        // Verify target is not occluded using paint-order hit testing before clicking.
        if let AgentAction::Click { .. } = &action {
            let paint_list = build_paint_list(&self.layout_tree, self.viewport, self.scroll_offset);
            let target_item = paint_list
                .iter()
                .find(|item| item.agent_id == Some(target_id))
                .copied()
                .ok_or(ActionError::NodeNotFound(target_id))?;

            let cx = target_item.clipped_viewport_rect.x + target_item.clipped_viewport_rect.width * 0.5;
            let cy = target_item.clipped_viewport_rect.y + target_item.clipped_viewport_rect.height * 0.5;
            if target_item.clipped_viewport_rect.width < 1.0 {
                return Err(ActionError::NodeOffscreen(target_id));
            }
            if let Some(hit) = hit_test_point(&paint_list, cx, cy) {
                if !self.layout_tree.is_ancestor_or_self(target_item.box_id, hit.box_id) {
                    return Err(ActionError::NodeOccluded {
                        target: target_id,
                        occluded_by: hit.agent_id,
                    });
                }
            }
        }

        // TypeText with press_enter submits the enclosing form after
        // typing (the Submit dispatch below); without it the action is
        // just an Input event.
        let press_enter = matches!(&action, AgentAction::TypeText { press_enter: true, .. });

        let synthetic = match action {
            AgentAction::Click { node_id, .. } => SyntheticEvent::Click { target: node_id },
            AgentAction::TypeText {
                node_id,
                text,
                clear_first,
                ..
            } => {
                // clear_first replaces the field; otherwise append to
                // the node's existing value (or "" when it has none).
                let next_value = if clear_first {
                    text
                } else {
                    let existing = self.doc.get(dom_id).value.clone().unwrap_or_default();
                    format!("{existing}{text}")
                };
                SyntheticEvent::Input {
                    target: node_id,
                    new_value: next_value,
                }
            }
            AgentAction::SelectOption { node_id, option_value } => SyntheticEvent::Input {
                target: node_id,
                new_value: option_value,
            },
            AgentAction::Focus { node_id } | AgentAction::ScrollToNode { node_id } => {
                SyntheticEvent::Focus { target: node_id }
            }
            AgentAction::ScrollBy { .. } => unreachable!(),
        };

        let mut report = self
            .js
            .dispatch_synthetic_event(&mut self.doc, synthetic)
            .map_err(|_| ActionError::NodeNotFound(target_id))?;

        // TypeText with press_enter: submit the enclosing form (if
        // any) after typing. A submit that reports a navigation takes
        // over `report.requested_navigation`, so the navigation block
        // below runs it before returning.
        if press_enter {
            if let Ok(submit_report) = self.js.dispatch_synthetic_event(
                &mut self.doc,
                SyntheticEvent::Submit { target: target_id },
            ) {
                if submit_report.requested_navigation.is_some() {
                    report.requested_navigation = submit_report.requested_navigation;
                }
                report.dom_mutated = report.dom_mutated || submit_report.dom_mutated;
            }
        }

        // Link click: the onclick dispatch reports the <a href> it hit.
        // Resolve it against the current document URL and navigate to
        // the destination *before* returning, so the document, DomEpoch
        // and FramePresented all update to the destination page and the
        // returned outcome carries the post-navigation epoch.
        if let Some(href) = report.requested_navigation {
            if let Some(url) = resolve_href(&self.doc.url, &href) {
                if let Some(new_epoch) = self.navigate_to(stream, &url, None).await {
                    return Ok(ActionOutcome {
                        new_epoch,
                        triggered_navigation: true,
                        focused_node: Some(target_id),
                    });
                }
            }
        }

        let (new_epoch, _) = self.relayout_and_commit();
        Ok(ActionOutcome {
            new_epoch,
            triggered_navigation: false,
            focused_node: Some(target_id),
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();

    let ipc_addr = env::var("AI_BROWSER_IPC_ADDR").unwrap_or_else(|_| "127.0.0.1:41990".into());
    let tab_id = TabId(
        env::var("AI_BROWSER_TAB_ID")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1),
    );
    let shm_dir = env::var("AI_BROWSER_SHM_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| env::temp_dir().join("ai_browser_shm"));

    tracing::info!(tab_id = tab_id.0, %ipc_addr, "tab_renderer starting (sandboxed worker)");
    let mut stream = TcpStream::connect(&ipc_addr).await?;
    let mut state = RendererState::new(tab_id, shm_dir);

    loop {
        let env: IpcEnvelope<ShellToRenderer> = match read_frame(&mut stream).await {
            Ok(msg) => msg,
            Err(err) => {
                tracing::info!("IPC channel closed: {err}");
                break;
            }
        };

        let req_id = env.request_id;
        match env.payload {
            ShellToRenderer::Shutdown => break,
            ShellToRenderer::ResizeViewport { width, height, .. } => {
                state.viewport = Rect {
                    x: 0.0,
                    y: 0.0,
                    width: width as f32,
                    height: height as f32,
                };
                let (new_epoch, interactive_nodes_changed) = state.relayout_and_commit();
                write_frame(
                    &mut stream,
                    &IpcEnvelope {
                        tab_id,
                        request_id: None,
                        payload: RendererToShell::DomEpochAdvanced {
                            new_epoch,
                            interactive_nodes_changed,
                        },
                    },
                )
                .await?;
            }
            ShellToRenderer::Navigate { url } => {
                let _ = state.navigate_to(&mut stream, &url, req_id).await;
            }
            ShellToRenderer::GetSemanticTree { viewport_only, max_nodes } => {
                let snap = state.extractor.extract(
                    &state.layout_tree,
                    state.epoch,
                    state.doc.url.clone(),
                    &state.doc.title,
                    state.viewport,
                    state.scroll_offset,
                    ExtractOptions {
                        viewport_only,
                        max_nodes: max_nodes as usize,
                    },
                );
                write_frame(
                    &mut stream,
                    &IpcEnvelope {
                        tab_id,
                        request_id: req_id,
                        payload: RendererToShell::SemanticTree(snap),
                    },
                )
                .await?;
            }
            ShellToRenderer::DiffSemanticTree { since_epoch } => {
                let diff = state.history.diff_since(since_epoch);
                write_frame(
                    &mut stream,
                    &IpcEnvelope {
                        tab_id,
                        request_id: req_id,
                        payload: RendererToShell::SemanticDiff(diff),
                    },
                )
                .await?;
            }
            ShellToRenderer::CaptureViewport { include_som_boxes } => {
                if let Some(frame) = state.rasterize_to_shm() {
                    let som_boxes: Vec<(AgentNodeId, Rect)> = if include_som_boxes {
                        state
                            .history
                            .latest()
                            .map(|s| {
                                s.nodes
                                    .iter()
                                    .filter(|n| n.interactive)
                                    .map(|n| (n.id, n.bounds))
                                    .collect()
                            })
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    write_frame(
                        &mut stream,
                        &IpcEnvelope {
                            tab_id,
                            request_id: req_id,
                            payload: RendererToShell::ViewportCaptured {
                                frame,
                                epoch: state.epoch,
                                som_boxes,
                            },
                        },
                    )
                    .await?;
                }
            }
            ShellToRenderer::WaitForNetworkIdle { quiet_window_ms, timeout_ms } => {
                let (timed_out, in_flight_requests) =
                    state.net.wait_for_idle(quiet_window_ms, timeout_ms).await;
                write_frame(
                    &mut stream,
                    &IpcEnvelope {
                        tab_id,
                        request_id: req_id,
                        payload: RendererToShell::NetworkIdleReached {
                            timed_out,
                            in_flight_requests,
                        },
                    },
                )
                .await?;
            }
            ShellToRenderer::PerformAction { expected_epoch, action } => {
                let result = state
                    .execute_action(&mut stream, expected_epoch, action)
                    .await;
                let advanced_epoch = result.as_ref().ok().map(|o| o.new_epoch);
                write_frame(
                    &mut stream,
                    &IpcEnvelope {
                        tab_id,
                        request_id: req_id,
                        payload: RendererToShell::ActionResult(result),
                    },
                )
                .await?;
                if let Some(new_epoch) = advanced_epoch {
                    let _ = write_frame(
                        &mut stream,
                        &IpcEnvelope {
                            tab_id,
                            request_id: None,
                            payload: RendererToShell::DomEpochAdvanced {
                                new_epoch,
                                interactive_nodes_changed: true,
                            },
                        },
                    )
                    .await;
                }
            }
            ShellToRenderer::HumanPointerClick { x, y, button: _ } => {
                // Human Take Over click: hit-test the paint list at the
                // pointer position and dispatch a real Click on whatever
                // interactive box is on top — the same onclick path the
                // AI's PerformAction uses, including link navigation.
                let paint_list =
                    build_paint_list(&state.layout_tree, state.viewport, state.scroll_offset);
                if let Some(hit) = hit_test_point(&paint_list, x, y) {
                    if let Some(target) = hit.agent_id {
                        if let Ok(report) = state.js.dispatch_synthetic_event(
                            &mut state.doc,
                            SyntheticEvent::Click { target },
                        ) {
                            // Link click: resolve the href and navigate
                            // via the shared helper. Any other outcome
                            // (plain click, unresolvable href, failed
                            // fetch) falls through to relayout + pushes.
                            let mut navigated = false;
                            if let Some(href) = report.requested_navigation {
                                if let Some(url) = resolve_href(&state.doc.url, &href) {
                                    navigated = state
                                        .navigate_to(&mut stream, &url, None)
                                        .await
                                        .is_some();
                                }
                            }
                            if !navigated {
                                let (new_epoch, _) = state.relayout_and_commit();
                                state.push_epoch_advanced(&mut stream, new_epoch).await;
                                state.push_frame_presented(&mut stream, new_epoch).await;
                            }
                        }
                    }
                }
            }
            ShellToRenderer::HumanScroll { delta_x, delta_y } => {
                state.scroll_offset.0 = (state.scroll_offset.0 + delta_x).max(0.0);
                state.scroll_offset.1 = (state.scroll_offset.1 + delta_y).max(0.0);
                let _ = state.relayout_and_commit();
            }
            ShellToRenderer::HumanKeyInput { key, modifiers: _ } => {
                // Human Take Over typing: acts on the currently focused
                // node, whatever it is. Unlike AI PerformAction, human
                // typing is permitted on password fields during Take
                // Over, so no role check is applied here.
                if let Some((dom_id, target)) = state
                    .doc
                    .nodes
                    .iter()
                    .find(|n| n.focused && n.agent_id.is_some())
                    .map(|n| (n.id, n.agent_id.expect("focused node has an agent id")))
                {
                    match key.as_str() {
                        "Enter" => {
                            // Submit the enclosing form (if any): a
                            // resolvable http/https navigation runs via
                            // the shared helper, otherwise relayout +
                            // pushes like a plain key press.
                            if let Ok(report) = state.js.dispatch_synthetic_event(
                                &mut state.doc,
                                SyntheticEvent::Submit { target },
                            ) {
                                let mut navigated = false;
                                if let Some(href) = report.requested_navigation {
                                    if let Some(url) = resolve_href(&state.doc.url, &href) {
                                        navigated = state
                                            .navigate_to(&mut stream, &url, None)
                                            .await
                                            .is_some();
                                    }
                                }
                                if !navigated {
                                    let (new_epoch, _) = state.relayout_and_commit();
                                    state.push_epoch_advanced(&mut stream, new_epoch).await;
                                    state.push_frame_presented(&mut stream, new_epoch).await;
                                }
                            }
                        }
                        "Backspace" => {
                            let mut value =
                                state.doc.get(dom_id).value.clone().unwrap_or_default();
                            value.pop();
                            if state
                                .js
                                .dispatch_synthetic_event(
                                    &mut state.doc,
                                    SyntheticEvent::Input {
                                        target,
                                        new_value: value,
                                    },
                                )
                                .is_ok()
                            {
                                let (new_epoch, _) = state.relayout_and_commit();
                                state.push_epoch_advanced(&mut stream, new_epoch).await;
                                state.push_frame_presented(&mut stream, new_epoch).await;
                            }
                        }
                        _ if key.chars().count() == 1 => {
                            let mut value =
                                state.doc.get(dom_id).value.clone().unwrap_or_default();
                            value.push_str(&key);
                            if state
                                .js
                                .dispatch_synthetic_event(
                                    &mut state.doc,
                                    SyntheticEvent::Input {
                                        target,
                                        new_value: value,
                                    },
                                )
                                .is_ok()
                            {
                                let (new_epoch, _) = state.relayout_and_commit();
                                state.push_epoch_advanced(&mut stream, new_epoch).await;
                                state.push_frame_presented(&mut stream, new_epoch).await;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    Ok(())
}
