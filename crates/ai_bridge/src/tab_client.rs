//! Concrete [`SubagentTabHandle`] implementation: `GatedTabClient`.
//!
//! Correlates `ShellToRenderer` / `RendererToShell` RPCs over
//! `ipc_proto::framing` (length-prefixed postcard `IpcEnvelope`s, matching
//! `bins/tab_renderer`), keeps a live `watch::Receiver<ObservedSnapshot>` so
//! `dispatch_gated_action` / `dispatch_gated_navigate` always evaluate policy
//! against the freshest DOM epoch (zero-TOCTOU), and forwards unsolicited
//! push events to `browser_shell`.
//!
//! All navigation / action routing goes strictly through
//! `dispatch::dispatch_gated_navigate` / `dispatch::dispatch_gated_action`.
//! Those dispatchers take a synchronous `FnOnce(ShellToRenderer)` ipc hook,
//! so the approved message is captured into a shared slot first and only
//! actually written to the wire after the dispatcher returns `Ok` — a denied
//! or user-rejected action therefore never reaches the renderer.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use ipc_proto::framing::{read_frame_with_deadline, write_frame, FRAME_COMPLETION_DEADLINE};
use ipc_proto::limits::{admit_renderer_envelope, RendererAdmission, MAX_PENDING_RPCS};
use ipc_proto::messages::{
    AgentAction, DiffError, HistoryDirection, IpcEnvelope, MouseButton, NavigationOutcome,
    PageNavigationKind, ProvenancedCapture, RendererToShell, ShellToRenderer,
};
use ipc_proto::types::{
    DomEpoch, LayoutPaintEpoch, NavigationId, ObservationEnvelope, ObservedSnapshot, RequestId,
    SemanticDiff, SemanticSnapshot, SnapshotEpochs, TabId, TaintedText,
};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch, Mutex, OwnedSemaphorePermit, Semaphore};

use crate::audit::{AuditLog, AuditOutcome, ConfirmationApprover, HumanInputContext};
use crate::dispatch::{self, ModalPrompt};
use crate::policy::PolicyEngine;
use crate::subagent::SubagentTabHandle;

/// Placeholder snapshot used to seed the live watch channel until the first
/// real `SemanticTree` arrives from the renderer.
fn placeholder_snapshot(tab_id: TabId) -> ObservedSnapshot {
    let _ = tab_id;
    ObservedSnapshot {
        content_valid: false,
        layout_epoch: LayoutPaintEpoch(0),
        readonly_nodes: Vec::new(),
        form_actions: Vec::new(),
        form_post_bodies: Vec::new(),
        form_post_field_lens: Vec::new(),
        link_destinations: Vec::new(),
        snapshot: SemanticSnapshot {
            epoch: DomEpoch(0),
            url: String::new(),
            title: TaintedText::from_untrusted(String::new()),
            viewport: ipc_proto::types::Rect {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.0,
            },
            scroll_offset: (0.0, 0.0),
            nodes: Vec::new(),
            has_opaque_canvas_or_webgl: false,
        },
    }
}

/// True when `new` is not older than `current` in either half
/// of the pair. Epochs only advance, so a publication older in
/// either half is a delayed duplicate and must never roll the
/// live pair back (Dot P2-02 on PR #86).
fn epoch_pair_not_older(new: SnapshotEpochs, current: SnapshotEpochs) -> bool {
    new.dom.0 >= current.dom.0 && new.layout.0 >= current.layout.0
}

/// The single publication path for the live snapshot (Dot
/// P2-02): the reader loop is the only writer, and every
/// publication is monotonic in both epoch halves. A fresh tree
/// at the same pair may replace invalidated content; an
/// invalidated placeholder never replaces valid content at the
/// same pair.
pub(crate) fn publish_observed(
    snapshot_tx: &watch::Sender<ObservedSnapshot>,
    observed: ObservedSnapshot,
) {
    snapshot_tx.send_modify(|current| {
        let new_pair = observed.epochs();
        let cur_pair = current.epochs();
        if !epoch_pair_not_older(new_pair, cur_pair) {
            return;
        }
        if new_pair == cur_pair && current.content_valid && !observed.content_valid {
            return;
        }
        *current = observed;
    });
}

/// An epoch-advance notification carries no fresh tree, so it
/// invalidates rather than relabels (Dot P2-01): nodes,
/// geometry, and (except for a navigation's own url/title)
/// identity are cleared and `content_valid` is false until a
/// real `SemanticTree` at the new pair arrives. Notifications
/// at or behind the live pair are ignored, so a delayed push
/// cannot roll epochs back or invalidate fresh content.
pub(crate) fn invalidate_observed(
    snapshot_tx: &watch::Sender<ObservedSnapshot>,
    dom: DomEpoch,
    layout: LayoutPaintEpoch,
    url_title: Option<(String, TaintedText)>,
) {
    let (url, title) =
        url_title.unwrap_or_else(|| (String::new(), TaintedText::from_untrusted(String::new())));
    publish_observed(
        snapshot_tx,
        ObservedSnapshot {
            content_valid: false,
            readonly_nodes: Vec::new(),
            form_actions: Vec::new(),
            form_post_bodies: Vec::new(),
            form_post_field_lens: Vec::new(),
            link_destinations: Vec::new(),
            layout_epoch: layout,
            snapshot: SemanticSnapshot {
                epoch: dom,
                url,
                title,
                viewport: ipc_proto::types::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 0.0,
                    height: 0.0,
                },
                scroll_offset: (0.0, 0.0),
                nodes: Vec::new(),
                has_opaque_canvas_or_webgl: false,
            },
        },
    );
}

/// One page request in wire order, bound to its originating commit.
struct PageRequest {
    action: PageRequestAction,
    navigation_id: NavigationId,
    epoch: DomEpoch,
    layout_epoch: LayoutPaintEpoch,
}

enum PageRequestAction {
    Traverse(HistoryDirection),
    Navigate {
        url: String,
        kind: PageNavigationKind,
    },
}

type PageRequestQueue = Arc<StdMutex<VecDeque<PageRequest>>>;

/// Cap on queued page requests awaiting a
/// pump (ADR-0091): the JS side holds a single pending
/// slot per commit, so a deeper queue means requests
/// arrived faster than the owner pumps — excess is
/// dropped, never accumulated.
pub const MAX_PAGE_TRAVERSAL_QUEUE: usize = 4;

/// Chain cap (ADR-0091): at most this many consecutive
/// page requests are honoured without an
/// intervening agent/human action, so a popstate
/// handler calling `history.back()` / `forward()` in a
/// ping-pong cannot walk the history unboundedly.
pub const MAX_PAGE_TRAVERSAL_CHAIN: usize = 4;

/// Write one frame wholly or retire the connection (Dot #166
/// loop2 P2). The write is bounded by `deadline`; on error,
/// timeout, or cancellation of the writing future, the
/// retire guard marks the client disconnected so a partially
/// written frame can never leave a half-usable stream that
/// later sends keep using. The caller additionally shuts the
/// write half down on the error/timeout paths it observes.
async fn write_frame_or_retire<W>(
    writer: &mut W,
    envelope: &IpcEnvelope<ShellToRenderer>,
    disconnected: &AtomicBool,
    deadline: Duration,
) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    struct RetireGuard<'a> {
        disconnected: &'a AtomicBool,
        armed: bool,
    }
    impl Drop for RetireGuard<'_> {
        fn drop(&mut self) {
            if self.armed {
                self.disconnected.store(true, Ordering::Release);
            }
        }
    }
    let mut guard = RetireGuard {
        disconnected,
        armed: true,
    };
    let result = match tokio::time::timeout(deadline, write_frame(writer, envelope)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(format!("ipc write failed: {err}")),
        Err(_elapsed) => Err(format!(
            "ipc write timed out after {deadline:?} (renderer not draining)"
        )),
    };
    if result.is_ok() {
        guard.armed = false;
    }
    result
}

/// Cancellation-safe pending-waiter registration (ADR-0097,
/// Dot #166 loop1 P2): the bookkeeping entry lives exactly as
/// long as the `send_request` future. Response, timeout, and
/// write-error paths remove it explicitly or via the reader;
/// if the caller drops/cancels the future mid-wait, this
/// guard's `Drop` removes it synchronously (hence the std
/// mutex), so a cancelled caller cannot leak quota on an
/// otherwise healthy idle connection. This bounds
/// bookkeeping only; I/O work is bounded separately by the
/// frame cap, the completion deadline, and `rpc_timeout`.
struct PendingGuard {
    pending: Arc<StdMutex<HashMap<RequestId, oneshot::Sender<RendererToShell>>>>,
    id: RequestId,
    /// Admission permit acquired before the owner task was
    /// spawned (Dot #166 loop3 P2); held for the whole RPC
    /// lifecycle so queued owner tasks count against the
    /// same bound as registered waiters.
    _permit: OwnedSemaphorePermit,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&self.id);
        }
    }
}

/// Concrete `SubagentTabHandle` speaking IPC to one sandboxed `tab_renderer`.
pub struct GatedTabClient {
    audit: AuditLog,
    approver: ConfirmationApprover,
    tab_id: TabId,
    write_half: Arc<Mutex<tokio::net::tcp::OwnedWriteHalf>>,
    pending: Arc<StdMutex<HashMap<RequestId, oneshot::Sender<RendererToShell>>>>,
    /// Admission bound (`MAX_PENDING_RPCS`) acquired before
    /// spawning the write-owner task, so RPCs queued behind
    /// the writer lock are bounded too, not only registered
    /// waiters (Dot #166 loop3 P2).
    rpc_admission: Arc<Semaphore>,
    next_request_id: Arc<AtomicU64>,
    /// Kept so the watch channel stays open for borrowers
    /// even if the reader task exits; the reader is the only
    /// writer (Dot P2-02).
    _snapshot_tx: watch::Sender<ObservedSnapshot>,
    snapshot_rx: watch::Receiver<ObservedSnapshot>,
    modal_tx: mpsc::Sender<ModalPrompt>,
    /// Directory holding `<shm_key>.rgba` frame files, when the caller can
    /// provide it. With `None`, `capture_som_png_base64` falls back to the
    /// base64 JSON descriptor (pure mock tests without disk SHM).
    shm_dir: Option<PathBuf>,
    /// Set by the background reader task when it exits on EOF / framing /
    /// transport error. Once set, `send_request` fails immediately instead
    /// of registering a waiter that can never be resolved (Task 07 gap:
    /// a dead renderer previously left pending RPCs hanging).
    disconnected: Arc<AtomicBool>,
    /// Capped shared queue, never forwarded to `push_tx`.
    page_traversals: PageRequestQueue,
    /// Consecutive honoured page requests since the last agent/human action.
    /// Reset by every agent navigate/action/traversal
    /// and every human input send.
    page_traversal_chain: Arc<StdMutex<usize>>,
    /// Bound on awaiting a single RPC response. On expiry the waiter is
    /// removed from `pending` (no leak) and the caller gets a timeout
    /// error; the client stays usable — a timeout is not a disconnect.
    rpc_timeout: Duration,
}

/// Default bound on a single RPC response.
const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Receive-side binding of a capture reply to the exact
/// request that produced it (ADR-0072, Dot P2-01):
/// provenance viewport must equal the requested
/// viewport, the raw capture epoch must equal the
/// requested DOM epoch, and PNG dimensions must equal
/// `round(viewport * scale)` per axis (the raster
/// contract). A reply describing some other capture —
/// however internally consistent — is refused.
fn verify_capture_binding(
    provenanced: &ProvenancedCapture,
    expected: SnapshotEpochs,
    viewport_width: u32,
    viewport_height: u32,
    scale: f32,
) -> Result<(), String> {
    let provenance = &provenanced.provenance;
    if provenance.viewport_width != viewport_width || provenance.viewport_height != viewport_height
    {
        return Err(format!(
            "frame provenance viewport {}x{} does not match requested {viewport_width}x{viewport_height}",
            provenance.viewport_width, provenance.viewport_height
        ));
    }
    if provenanced.capture.epoch != expected.dom {
        return Err(format!(
            "capture epoch {} does not match requested {}",
            provenanced.capture.epoch.0, expected.dom.0
        ));
    }
    if !scale.is_finite() || !(0.25..=4.0).contains(&scale) {
        return Err(format!("capture scale {scale} outside the raster bounds"));
    }
    let expected_width = (viewport_width as f32 * scale).round() as u32;
    let expected_height = (viewport_height as f32 * scale).round() as u32;
    if provenanced.capture.width != expected_width || provenanced.capture.height != expected_height
    {
        return Err(format!(
            "capture dimensions {}x{} do not match viewport {viewport_width}x{viewport_height} at scale {scale} ({expected_width}x{expected_height})",
            provenanced.capture.width, provenanced.capture.height
        ));
    }
    Ok(())
}

impl GatedTabClient {
    /// Wrap an already-connected `TcpStream` (the shell side of the channel
    /// `tab_renderer` connects to) and spawn the background reader task.
    ///
    /// `modal_tx` is the shell confirmation-UI channel consumed by
    /// `browser_shell`; the test harness auto-approves from it.
    /// `push_tx` receives unsolicited push events (`DomEpochAdvanced`,
    /// `FramePresented`, `NavigationCommitted`, `StructuredApiIntercepted`)
    /// for `browser_shell` to consume later; `None` drops them.
    pub fn new(
        stream: TcpStream,
        tab_id: TabId,
        modal_tx: mpsc::Sender<ModalPrompt>,
        push_tx: Option<mpsc::Sender<RendererToShell>>,
    ) -> Self {
        let (read_half, write_half) = stream.into_split();
        let pending: Arc<StdMutex<HashMap<RequestId, oneshot::Sender<RendererToShell>>>> =
            Arc::new(StdMutex::new(HashMap::new()));
        let (snapshot_tx, snapshot_rx) = watch::channel(placeholder_snapshot(tab_id));

        let disconnected = Arc::new(AtomicBool::new(false));
        let page_traversals: PageRequestQueue = Arc::new(StdMutex::new(VecDeque::new()));
        let reader_pending = Arc::clone(&pending);
        let reader_snapshot_tx = snapshot_tx.clone();
        let reader_push_tx = push_tx.clone();
        let reader_disconnected = Arc::clone(&disconnected);
        let reader_page_traversals = Arc::clone(&page_traversals);
        tokio::spawn(async move {
            reader_loop(
                tab_id,
                read_half,
                reader_pending,
                reader_snapshot_tx,
                reader_push_tx,
                reader_disconnected,
                reader_page_traversals,
            )
            .await;
        });

        Self {
            tab_id,
            write_half: Arc::new(Mutex::new(write_half)),
            pending,
            rpc_admission: Arc::new(Semaphore::new(MAX_PENDING_RPCS)),
            next_request_id: Arc::new(AtomicU64::new(1)),
            _snapshot_tx: snapshot_tx,
            snapshot_rx,
            modal_tx,
            shm_dir: None,
            disconnected,
            page_traversals,
            page_traversal_chain: Arc::new(StdMutex::new(0)),
            rpc_timeout: DEFAULT_RPC_TIMEOUT,
            audit: AuditLog::default(),
            approver: ConfirmationApprover::default(),
        }
    }

    pub fn with_audit_log(mut self, log: AuditLog) -> Self {
        self.audit = log;
        self
    }

    /// Set by the owner of the confirmation channel; defaults to Harness.
    pub fn with_confirmation_approver(mut self, approver: ConfirmationApprover) -> Self {
        self.approver = approver;
        self
    }

    pub fn audit_log(&self) -> AuditLog {
        self.audit.clone()
    }

    /// Point the client at the shared-memory directory holding
    /// `<shm_key>.rgba` frames so `capture_som_png_base64` can return a
    /// real PNG instead of the JSON-descriptor fallback. Builder style so
    /// existing callers (`GatedTabClient::new(...)`) stay ergonomic.
    pub fn with_shm_dir(mut self, dir: PathBuf) -> Self {
        self.shm_dir = Some(dir);
        self
    }

    /// Bound how long a single RPC waits for its response before failing
    /// with a timeout error (default 10s). Builder style so existing
    /// callers (`GatedTabClient::new(...)`) stay ergonomic.
    pub fn with_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.rpc_timeout = timeout;
        self
    }

    /// An agent/human action intervenes (ADR-0091):
    /// the consecutive page-traversal chain resets, so
    /// the next page request starts a fresh chain.
    fn reset_page_traversal_chain(&self) {
        *self
            .page_traversal_chain
            .lock()
            .expect("page traversal chain lock") = 0;
    }

    /// True once the background reader has exited (EOF / framing /
    /// transport error) or a write to the renderer has failed.
    pub fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Acquire)
    }

    /// Live snapshot receiver for zero-TOCTOU policy evaluation.
    pub fn live_snapshot_receiver(&self) -> watch::Receiver<ObservedSnapshot> {
        self.snapshot_rx.clone()
    }

    /// Policy-gated deterministic PNG capture (PR #73):
    /// dispatch evaluates `PolicyEngine::evaluate_capture`
    /// against the live snapshot first; a denied or stale
    /// capture never reaches the renderer. ADR-0072: the
    /// reply's provenance is then hard-deny checked
    /// (`evaluate_frame_provenance` — origin, epochs,
    /// consistency, redaction area) against the snapshot
    /// origin at request time before the frame is handed
    /// to any consumer; there is no deliver-with-warning
    /// path.
    pub async fn capture_frame_png(
        &self,
        policy: &mut PolicyEngine,
        expected: SnapshotEpochs,
        viewport_width: u32,
        viewport_height: u32,
        scale: f32,
    ) -> Result<ProvenancedCapture, String> {
        Ok(self
            .capture_verified_provenanced(policy, expected, viewport_width, viewport_height, scale)
            .await?
            .into_capture())
    }

    /// [`GatedTabClient::capture_frame_png`] keeping the
    /// verification token (ADR-0079), so
    /// `capture_verified_frame_png` builds the frame
    /// from proof of verification instead of re-running
    /// sha256 + decode or trusting caller discipline.
    async fn capture_verified_provenanced(
        &self,
        policy: &mut PolicyEngine,
        expected: SnapshotEpochs,
        viewport_width: u32,
        viewport_height: u32,
        scale: f32,
    ) -> Result<crate::visual_verify::VerifiedProvenancedCapture, String> {
        let snapshot_url = self.snapshot_rx.borrow().snapshot.url.clone();
        let pending_msg: Arc<StdMutex<Option<ShellToRenderer>>> = Arc::new(StdMutex::new(None));
        let pending_msg_for_hook = Arc::clone(&pending_msg);
        let live_rx = self.snapshot_rx.clone();
        policy.set_audit_context(self.audit.clone(), self.approver);
        dispatch::dispatch_gated_capture_epochs(
            policy,
            expected,
            viewport_width,
            viewport_height,
            scale,
            &live_rx,
            move |msg| {
                *pending_msg_for_hook.lock().expect("pending msg lock") = Some(msg);
            },
        )
        .map_err(|err| err.to_string())?;
        let msg = pending_msg
            .lock()
            .expect("pending msg lock")
            .take()
            .ok_or_else(|| "dispatch approved capture but produced no IPC message".to_string())?;
        match self.send_request(msg).await? {
            RendererToShell::FramePngCapture(result) => {
                let provenanced = result.map_err(|err| format!("capture failed: {err:?}"))?;
                verify_capture_binding(
                    &provenanced,
                    expected,
                    viewport_width,
                    viewport_height,
                    scale,
                )?;
                // Dot #88 loop 2 P2-01: same actual-PNG
                // integrity verification as the verified
                // path (dimensions + checksum + decode),
                // so headless/plain consumers of this
                // method are protected identically. The
                // token carries that proof (ADR-0079).
                let verified =
                    crate::visual_verify::VerifiedProvenancedCapture::verify(provenanced)
                        .map_err(|err| format!("capture integrity verification failed: {err}"))?;
                match policy.evaluate_frame_provenance(
                    &verified.as_capture().provenance,
                    expected,
                    &snapshot_url,
                ) {
                    crate::policy::PolicyDecision::AutoAllow => Ok(verified),
                    crate::policy::PolicyDecision::HardDeny(violation) => {
                        Err(format!("frame provenance denied by policy: {violation}"))
                    }
                    crate::policy::PolicyDecision::RequireConfirmation(_) => {
                        Err("frame provenance requires confirmation".to_string())
                    }
                }
            }
            other => Err(format!(
                "unexpected IPC response to CaptureFramePng: {other:?}"
            )),
        }
    }

    /// [`GatedTabClient::capture_frame_png`] wrapped as a
    /// [`crate::visual_verify::VerifiedFrame`] for the
    /// visual-diff hook (PR5). Integrity verification
    /// runs exactly once (ADR-0077) and the frame is
    /// built from the verification token (ADR-0079),
    /// never from an unverified capture.
    pub async fn capture_verified_frame_png(
        &self,
        policy: &mut PolicyEngine,
        expected: SnapshotEpochs,
        viewport_width: u32,
        viewport_height: u32,
        scale: f32,
    ) -> Result<crate::visual_verify::VerifiedFrame, String> {
        let capture = self
            .capture_verified_provenanced(policy, expected, viewport_width, viewport_height, scale)
            .await?;
        Ok(crate::visual_verify::VerifiedFrame::from_verified_provenanced_capture(capture))
    }

    /// Send `ShellToRenderer::Shutdown` without awaiting a reply: the
    /// renderer exits its IPC loop without responding, so registering a
    /// waiter would hang until the channel closes. Best-effort — returns
    /// `Err` only if the frame cannot be written.
    pub async fn shutdown(&self) -> Result<(), String> {
        if self.is_disconnected() {
            return Err("renderer IPC disconnected".to_string());
        }
        let envelope = IpcEnvelope {
            tab_id: self.tab_id,
            request_id: None,
            payload: ShellToRenderer::Shutdown,
        };
        let mut writer = self.write_half.lock().await;
        write_frame(&mut *writer, &envelope).await.map_err(|err| {
            self.disconnected.store(true, Ordering::Release);
            format!("ipc shutdown write failed: {err}")
        })
    }

    /// Resize the renderer viewport (fire-and-forget, like
    /// `shutdown`: the renderer answers with a
    /// `LayoutPaintEpochAdvanced` push, not an RPC reply).
    /// Ordering is the synchronization: IPC frames are
    /// handled sequentially, so a snapshot requested after
    /// this write observes the new geometry — callers
    /// that bind a viewport (corpus benchmark, ADR-0074)
    /// verify `snapshot.viewport` against it.
    pub async fn resize_viewport(&self, width: u32, height: u32) -> Result<(), String> {
        if self.is_disconnected() {
            return Err("renderer IPC disconnected".to_string());
        }
        let envelope = IpcEnvelope {
            tab_id: self.tab_id,
            request_id: None,
            payload: ShellToRenderer::ResizeViewport {
                width,
                height,
                scale_factor: 1.0,
            },
        };
        let mut writer = self.write_half.lock().await;
        write_frame(&mut *writer, &envelope).await.map_err(|err| {
            self.disconnected.store(true, Ordering::Release);
            format!("ipc resize viewport write failed: {err}")
        })
    }

    /// Send an unsolicited human pointer click to the renderer
    /// (fire-and-forget): the renderer sends no RPC reply to
    /// `HumanPointerClick`, so no waiter is registered — the resulting
    /// `DomEpochAdvanced` / `FramePresented` pushes arrive via the push
    /// channel instead. Honors `is_disconnected()`: a dead renderer
    /// fails immediately, and a failed write marks the client
    /// disconnected like `shutdown()` does.
    pub async fn send_human_click(
        &self,
        x: f32,
        y: f32,
        button: MouseButton,
    ) -> Result<(), String> {
        self.send_human_click_as(HumanInputContext::Gui, x, y, button)
            .await
    }

    /// As `send_human_click`, with the shell phase captured at
    /// input receipt so audit distinguishes ordinary GUI input
    /// from takeover input (Dot #159 loop1 P2-02).
    pub async fn send_human_click_as(
        &self,
        context: HumanInputContext,
        x: f32,
        y: f32,
        button: MouseButton,
    ) -> Result<(), String> {
        self.reset_page_traversal_chain();
        if self.is_disconnected() {
            return Err("renderer IPC disconnected".to_string());
        }
        let envelope = IpcEnvelope {
            tab_id: self.tab_id,
            request_id: None,
            payload: ShellToRenderer::HumanPointerClick { x, y, button },
        };
        let mut writer = self.write_half.lock().await;
        write_frame(&mut *writer, &envelope).await.map_err(|err| {
            self.disconnected.store(true, Ordering::Release);
            format!("ipc human click write failed: {err}")
        })?;
        self.audit
            .record(context.source(), AuditOutcome::HumanInput, "human_click");
        Ok(())
    }

    /// Send an unsolicited human key press to the renderer
    /// (fire-and-forget): the renderer sends no RPC reply to
    /// `HumanKeyInput`, so no waiter is registered — the resulting
    /// `DomEpochAdvanced` / `FramePresented` / `NavigationCommitted`
    /// pushes arrive via the push channel instead. Honors
    /// `is_disconnected()` exactly like `send_human_click`.
    pub async fn send_human_key(
        &self,
        key: impl Into<String>,
        modifiers: u8,
    ) -> Result<(), String> {
        self.send_human_key_as(HumanInputContext::Gui, key, modifiers)
            .await
    }

    /// As `send_human_key`, with shell-phase audit context.
    pub async fn send_human_key_as(
        &self,
        context: HumanInputContext,
        key: impl Into<String>,
        modifiers: u8,
    ) -> Result<(), String> {
        self.reset_page_traversal_chain();
        if self.is_disconnected() {
            return Err("renderer IPC disconnected".to_string());
        }
        let envelope = IpcEnvelope {
            tab_id: self.tab_id,
            request_id: None,
            payload: ShellToRenderer::HumanKeyInput {
                key: key.into(),
                modifiers,
            },
        };
        let mut writer = self.write_half.lock().await;
        write_frame(&mut *writer, &envelope).await.map_err(|err| {
            self.disconnected.store(true, Ordering::Release);
            format!("ipc human key write failed: {err}")
        })?;
        self.audit
            .record(context.source(), AuditOutcome::HumanInput, "human_key");
        Ok(())
    }

    /// Send an unsolicited human scroll to the renderer
    /// (fire-and-forget), mirroring `send_human_click`: no RPC
    /// reply is registered, and `is_disconnected()` is honored
    /// the same way. Added for issue #56 (Take Over wheel input
    /// forwarding).
    pub async fn send_human_scroll(
        &self,
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
    ) -> Result<(), String> {
        self.reset_page_traversal_chain();
        if self.is_disconnected() {
            return Err("renderer IPC disconnected".to_string());
        }
        let envelope = IpcEnvelope {
            tab_id: self.tab_id,
            request_id: None,
            payload: ShellToRenderer::HumanScroll {
                x,
                y,
                delta_x,
                delta_y,
            },
        };
        let mut writer = self.write_half.lock().await;
        write_frame(&mut *writer, &envelope).await.map_err(|err| {
            self.disconnected.store(true, Ordering::Release);
            format!("ipc human scroll write failed: {err}")
        })
    }

    /// Peek the exact history entry a traversal would
    /// land on (ADR-0082), bound to the navigation /
    /// epoch pair it was read at.
    async fn peek_history(
        &self,
        direction: HistoryDirection,
    ) -> Result<(Option<String>, bool, NavigationId, SnapshotEpochs), String> {
        match self
            .send_request(ShellToRenderer::PeekHistory { direction })
            .await?
        {
            RendererToShell::HistoryTarget {
                direction: replied,
                url,
                same_document,
                navigation_id,
                epoch,
                layout_epoch,
            } if replied == direction => Ok((
                url,
                same_document,
                navigation_id,
                SnapshotEpochs {
                    dom: epoch,
                    layout: layout_epoch,
                },
            )),
            other => Err(format!("unexpected IPC response to PeekHistory: {other:?}")),
        }
    }

    /// Policy-gated history dispatch (ADR-0082): the
    /// peeked target is evaluated against the live
    /// observed snapshot (budget, destination gate,
    /// modal confirmation) and only then sent, with
    /// the target bound into the message as
    /// `expected_target`. Returns the fresh
    /// ObservationEnvelope afterwards. The renderer
    /// answers `NavigationCommitted` after traversing
    /// (or immediately with the current document at a
    /// bound / about:blank no-op) and
    /// `NavigationFailed` when the traversal/reload
    /// fetch fails (Dot #107 loop2 P1) — surfaced as
    /// `Err` below, document and cursor preserved
    /// renderer-side for a retry. Never hangs.
    async fn gated_history(
        &self,
        policy: &mut PolicyEngine,
        action_kind: &'static str,
        target: Option<String>,
        payload: ShellToRenderer,
    ) -> Result<ObservationEnvelope, String> {
        let pending_msg: Arc<StdMutex<Option<ShellToRenderer>>> = Arc::new(StdMutex::new(None));
        let pending_msg_for_hook = Arc::clone(&pending_msg);
        let live_rx = self.snapshot_rx.clone();
        policy.set_audit_context(self.audit.clone(), self.approver);
        dispatch::dispatch_gated_history(
            policy,
            action_kind,
            target,
            payload,
            &live_rx,
            &self.modal_tx,
            move |msg| {
                *pending_msg_for_hook.lock().expect("pending msg lock") = Some(msg);
            },
        )
        .await
        .map_err(|err| err.to_string())?;
        let msg = pending_msg
            .lock()
            .expect("pending msg lock")
            .take()
            .ok_or_else(|| {
                "dispatch approved history traversal but produced no IPC message".to_string()
            })?;
        match self.send_request(msg).await? {
            RendererToShell::NavigationCommitted { .. } => self.snapshot(false).await,
            RendererToShell::NavigationFailed => {
                Err("renderer failed to fetch the history target".to_string())
            }
            other => Err(format!(
                "unexpected IPC response to navigation history RPC: {other:?}"
            )),
        }
    }

    /// Shared back/forward flow: peek the target (and
    /// whether it is same-document, ADR-0088 — the
    /// destination gate below is identical either way;
    /// same-document only tells the renderer not to
    /// fetch, it never skips policy),
    /// take a fresh envelope, and refuse when the
    /// peek belongs to a different navigation/epoch
    /// pair than the envelope policy will evaluate
    /// (stale peek — re-observe, never guess).
    async fn gated_traverse(
        &self,
        policy: &mut PolicyEngine,
        direction: HistoryDirection,
    ) -> Result<ObservationEnvelope, String> {
        self.reset_page_traversal_chain();
        let (target, same_document, peek_navigation, peek_epochs) =
            self.peek_history(direction).await?;
        let envelope = self.snapshot(false).await?;
        if envelope.navigation_id != peek_navigation || envelope.epochs() != peek_epochs {
            return Err(
                "history peek is stale (navigation changed); re-observe before traversing"
                    .to_string(),
            );
        }
        let (action_kind, payload) = match direction {
            HistoryDirection::Back => (
                "go_back",
                ShellToRenderer::GoBack {
                    expected_target: target.clone(),
                    expected_same_document: same_document,
                    gate: policy.navigation_gate(Some(&envelope.url)),
                },
            ),
            HistoryDirection::Forward => (
                "go_forward",
                ShellToRenderer::GoForward {
                    expected_target: target.clone(),
                    expected_same_document: same_document,
                    gate: policy.navigation_gate(Some(&envelope.url)),
                },
            ),
        };
        self.gated_history(policy, action_kind, target, payload)
            .await
    }

    /// Go back one entry in the tab's session
    /// history, policy-gated on the exact target.
    pub async fn go_back(&self, policy: &mut PolicyEngine) -> Result<ObservationEnvelope, String> {
        self.gated_traverse(policy, HistoryDirection::Back).await
    }

    /// Go forward one entry in the tab's session
    /// history, policy-gated on the exact target.
    pub async fn go_forward(
        &self,
        policy: &mut PolicyEngine,
    ) -> Result<ObservationEnvelope, String> {
        self.gated_traverse(policy, HistoryDirection::Forward).await
    }

    /// Pump history traversal and assign/href requests in wire order.
    /// Only requests bound to a fresh observation and auto-allowed by
    /// policy can run. Traversals must also peek a same-document entry.
    /// Both share a chain cap and neither can prompt for confirmation.
    /// Returns the latest committed observation, or `None` if none moved.
    /// Owners pump after initial navigation or action, before observing.
    /// The public name is retained for existing owners.
    pub async fn pump_page_history_traversals(
        &self,
        policy: &mut PolicyEngine,
    ) -> Result<Option<ObservationEnvelope>, String> {
        let mut latest: Option<ObservationEnvelope> = None;
        loop {
            let request = {
                let mut queue = self
                    .page_traversals
                    .lock()
                    .expect("page traversal queue lock");
                queue.pop_front()
            };
            let Some(request) = request else {
                break;
            };
            if *self
                .page_traversal_chain
                .lock()
                .expect("page traversal chain lock")
                >= MAX_PAGE_TRAVERSAL_CHAIN
            {
                // Ping-pong cap: drop this and everything
                // queued behind it.
                self.page_traversals
                    .lock()
                    .expect("page traversal queue lock")
                    .clear();
                break;
            }
            let envelope = self.snapshot(false).await?;
            if envelope.navigation_id != request.navigation_id
                || envelope.epochs().dom != request.epoch
                || envelope.epochs().layout != request.layout_epoch
            {
                continue;
            }
            policy.set_audit_context(self.audit.clone(), self.approver);
            let mut approved = None;
            match request.action {
                PageRequestAction::Navigate { url, kind } => {
                    let payload = ShellToRenderer::PageNavigate {
                        url,
                        kind,
                        expected_navigation: request.navigation_id,
                        expected_epoch: request.epoch,
                        expected_layout_epoch: request.layout_epoch,
                        gate: policy.navigation_gate(Some(&envelope.url)),
                    };
                    let _ = dispatch::dispatch_page_navigation(
                        policy,
                        payload,
                        &self.snapshot_rx,
                        |msg| approved = Some(msg),
                    );
                }
                PageRequestAction::Traverse(direction) => {
                    let (target, same_document, peek_navigation, peek_epochs) =
                        self.peek_history(direction).await?;
                    if peek_navigation != envelope.navigation_id
                        || peek_epochs != envelope.epochs()
                        || !same_document
                    {
                        continue;
                    }
                    let (action_kind, payload) = match direction {
                        HistoryDirection::Back => (
                            "page_go_back",
                            ShellToRenderer::GoBack {
                                expected_target: target.clone(),
                                expected_same_document: same_document,
                                gate: policy.navigation_gate(Some(&envelope.url)),
                            },
                        ),
                        HistoryDirection::Forward => (
                            "page_go_forward",
                            ShellToRenderer::GoForward {
                                expected_target: target.clone(),
                                expected_same_document: same_document,
                                gate: policy.navigation_gate(Some(&envelope.url)),
                            },
                        ),
                    };
                    let _ = dispatch::dispatch_page_history(
                        policy,
                        action_kind,
                        target,
                        payload,
                        &self.snapshot_rx,
                        |msg| approved = Some(msg),
                    );
                }
            }
            let Some(msg) = approved else {
                continue;
            };
            match self.send_request(msg).await? {
                RendererToShell::NavigationCommitted { .. } => {
                    *self
                        .page_traversal_chain
                        .lock()
                        .expect("page traversal chain lock") += 1;
                    latest = Some(self.snapshot(false).await?);
                }
                RendererToShell::NavigationFailed => continue,
                _ => return Err("unexpected IPC response to page request".into()),
            }
        }
        Ok(latest)
    }

    /// Re-fetch the current document, policy-gated on
    /// its URL. `bypass_cache` is accepted for API
    /// compatibility; the renderer holds no cache, so
    /// it is ignored there.
    pub async fn reload(
        &self,
        policy: &mut PolicyEngine,
        bypass_cache: bool,
    ) -> Result<ObservationEnvelope, String> {
        self.reset_page_traversal_chain();
        let envelope = self.snapshot(false).await?;
        let target = envelope.url.clone();
        // Dot #107 loop1 P1: bind the IPC to the exact
        // document URL + navigation policy evaluates,
        // so the renderer can never fetch the history
        // entry's pre-redirect URL instead.
        self.gated_history(
            policy,
            "reload",
            Some(target.clone()),
            ShellToRenderer::Reload {
                bypass_cache,
                expected_url: target,
                expected_navigation: envelope.navigation_id,
                gate: policy.navigation_gate(Some(&envelope.url)),
            },
        )
        .await
    }

    /// Send one RPC and await the response paired by `RequestId`.
    ///
    /// Fail-fast: if the reader has already reported the renderer gone,
    /// return immediately without registering a waiter. Bounded: the
    /// response wait is wrapped in `self.rpc_timeout`; on expiry the
    /// waiter is removed so a late response cannot leak it.
    async fn send_request(&self, payload: ShellToRenderer) -> Result<RendererToShell, String> {
        if self.is_disconnected() {
            return Err("renderer IPC disconnected".to_string());
        }
        // Admission before spawn/queue (Dot #166 loop3 P2):
        // the permit bounds owner tasks waiting on the writer
        // lock as well as registered waiters; past the cap a
        // caller fails closed immediately instead of queueing
        // unbounded payload-carrying work.
        let permit = Arc::clone(&self.rpc_admission)
            .try_acquire_owned()
            .map_err(|_| format!("ipc pending rpc limit reached ({MAX_PENDING_RPCS})"))?;
        // Single write owner (Dot #166 loop2 P2): a spawned
        // task owns lock acquisition, id allocation, waiter
        // registration, and the frame write, so cancelling
        // the caller future can never abandon a half-written
        // frame or hold the writer lock without a deadline.
        // The owner either writes the frame wholly (bounded
        // by FRAME_COMPLETION_DEADLINE) or retires the
        // connection. The PendingGuard is created at
        // registration and travels with the handoff (loop3
        // P2): if the caller cancels before consuming it,
        // dropping the unconsumed tuple removes the waiter
        // and releases the admission permit.
        let (result_tx, result_rx) = oneshot::channel::<
            Result<(PendingGuard, oneshot::Receiver<RendererToShell>), String>,
        >();
        let write_half = Arc::clone(&self.write_half);
        let pending = Arc::clone(&self.pending);
        let next_request_id = Arc::clone(&self.next_request_id);
        let disconnected = Arc::clone(&self.disconnected);
        let tab_id = self.tab_id;
        tokio::spawn(async move {
            let mut writer = write_half.lock().await;
            // Recheck after acquiring the lock: the connection
            // may have been retired, or the caller may have
            // cancelled while queued, before any frame starts.
            // Work that has not started is abandoned without
            // touching the wire; a started frame is completed
            // wholly or the connection is retired below.
            if disconnected.load(Ordering::Acquire) {
                let _ = result_tx.send(Err("renderer IPC disconnected".to_string()));
                return;
            }
            if result_tx.is_closed() {
                return;
            }
            // Serialize id allocation with the wire write
            // (Dot #166 loop1 P2): wire order equals
            // allocation order, matching the renderer's
            // replay guard.
            let id = RequestId(next_request_id.fetch_add(1, Ordering::Relaxed));
            let (tx, rx) = oneshot::channel();
            pending.lock().expect("pending lock").insert(id, tx);
            let guard = PendingGuard {
                pending: Arc::clone(&pending),
                id,
                _permit: permit,
            };
            let envelope = IpcEnvelope {
                tab_id,
                request_id: Some(id),
                payload,
            };
            match write_frame_or_retire(
                &mut *writer,
                &envelope,
                &disconnected,
                FRAME_COMPLETION_DEADLINE,
            )
            .await
            {
                Ok(()) => {
                    drop(writer);
                    // On caller cancellation this send fails
                    // and the returned tuple (guard + rx) is
                    // dropped here, removing the waiter.
                    let _ = result_tx.send(Ok((guard, rx)));
                }
                Err(err) => {
                    drop(guard);
                    disconnected.store(true, Ordering::Release);
                    let _ = writer.shutdown().await;
                    let _ = result_tx.send(Err(err));
                }
            }
        });
        let (_guard, rx) = result_rx
            .await
            .map_err(|_| "ipc write owner exited".to_string())??;
        match tokio::time::timeout(self.rpc_timeout, rx).await {
            Ok(Ok(msg)) => Ok(msg),
            Ok(Err(_closed)) => {
                Err("ipc response channel closed (renderer disconnected)".to_string())
            }
            Err(_elapsed) => Err(format!(
                "ipc rpc timed out after {:?} (renderer unresponsive)",
                self.rpc_timeout
            )),
        }
    }
}

/// Background reader: owns the read half, resolves `RequestId`-paired
/// responses, keeps the live snapshot current, and forwards pushes.
///
/// On EOF / framing / transport error it marks the client disconnected
/// and drains `pending`: dropping each `oneshot::Sender` closes its
/// receiver, so every in-flight caller fails immediately instead of
/// hanging on a renderer that will never answer.
async fn reader_loop(
    tab_id: TabId,
    mut read_half: tokio::net::tcp::OwnedReadHalf,
    pending: Arc<StdMutex<HashMap<RequestId, oneshot::Sender<RendererToShell>>>>,
    snapshot_tx: watch::Sender<ObservedSnapshot>,
    push_tx: Option<mpsc::Sender<RendererToShell>>,
    disconnected: Arc<AtomicBool>,
    page_traversals: PageRequestQueue,
) {
    loop {
        let envelope: IpcEnvelope<RendererToShell> =
            match read_frame_with_deadline(&mut read_half, FRAME_COMPLETION_DEADLINE).await {
                Ok(env) => env,
                Err(_) => break,
            };
        // Admission before any state change (ADR-0097): tab
        // binding, structural resource limits, and
        // response/push classification against the pending
        // set. A limit violation is a protocol failure,
        // treated exactly like a framing error: disconnect
        // and drain pending below. A duplicate, replayed,
        // unknown-id, or misclassified envelope is dropped
        // whole — it must not republish a snapshot, reach the
        // push channel, or enter the page queue.
        let request_is_pending = match envelope.request_id {
            Some(id) => pending.lock().expect("pending lock").contains_key(&id),
            None => false,
        };
        let admission = match admit_renderer_envelope(&envelope, tab_id, request_is_pending) {
            Ok(admission) => admission,
            Err(_) => break,
        };
        let msg = envelope.payload;
        if admission == RendererAdmission::Drop {
            continue;
        }
        if admission == RendererAdmission::Response {
            let Some(id) = envelope.request_id else {
                continue;
            };
            // The waiter may have timed out and removed itself
            // since the admission check; then the response is
            // late and dropped like a duplicate.
            let Some(tx) = pending.lock().expect("pending lock").remove(&id) else {
                continue;
            };
            // Keep the live snapshot current for zero-TOCTOU
            // dispatch, even for messages that are also RPC
            // responses.
            match &msg {
                RendererToShell::SemanticTree { observed, .. } => {
                    publish_observed(&snapshot_tx, observed.clone());
                }
                RendererToShell::ViewportCaptured {
                    epoch,
                    layout_epoch,
                    ..
                } => {
                    // A capture at the live pair changes
                    // nothing; a capture naming a newer pair
                    // means a push was missed, so fail safe
                    // and invalidate.
                    invalidate_observed(&snapshot_tx, *epoch, *layout_epoch, None);
                }
                RendererToShell::NavigationCommitted {
                    url,
                    title,
                    epoch,
                    layout_epoch,
                    ..
                } => {
                    invalidate_observed(
                        &snapshot_tx,
                        *epoch,
                        *layout_epoch,
                        Some((url.clone(), title.clone())),
                    );
                }
                _ => {}
            }
            let _ = tx.send(msg);
            continue;
        }

        match &msg {
            RendererToShell::DomEpochAdvanced {
                new_epoch,
                layout_epoch,
                ..
            } => {
                invalidate_observed(&snapshot_tx, *new_epoch, *layout_epoch, None);
            }
            RendererToShell::LayoutPaintEpochAdvanced {
                epoch,
                new_layout_epoch,
            } => {
                // Scroll/resize/reflow without a DOM mutation:
                // invalidate the live content at the new pair so
                // a stale action hard-denies in policy before
                // IPC, and no stale node is relabeled with the
                // new layout epoch (ADR-0070, Dot P2-01).
                invalidate_observed(&snapshot_tx, *epoch, *new_layout_epoch, None);
            }
            RendererToShell::NavigationCommitted {
                url,
                title,
                epoch,
                layout_epoch,
                ..
            } => {
                invalidate_observed(
                    &snapshot_tx,
                    *epoch,
                    *layout_epoch,
                    Some((url.clone(), title.clone())),
                );
            }
            _ => {}
        }

        // Intercept both page request kinds before the optional push channel.
        let request = match msg {
            RendererToShell::PageHistoryTraversalRequested {
                direction,
                navigation_id,
                epoch,
                layout_epoch,
            } => PageRequest {
                action: PageRequestAction::Traverse(direction),
                navigation_id,
                epoch,
                layout_epoch,
            },
            RendererToShell::PageNavigationRequested {
                url,
                kind,
                navigation_id,
                epoch,
                layout_epoch,
            } => PageRequest {
                action: PageRequestAction::Navigate { url, kind },
                navigation_id,
                epoch,
                layout_epoch,
            },
            other => {
                if let Some(tx) = &push_tx {
                    let _ = tx.try_send(other);
                }
                continue;
            }
        };
        let mut queue = page_traversals.lock().expect("page request queue lock");
        if queue.len() < MAX_PAGE_TRAVERSAL_QUEUE {
            queue.push_back(request);
        }
    }
    // EOF / framing / deadline / limit violation: mark
    // disconnected and fail every in-flight RPC now — dropping
    // the senders closes their receivers, so `send_request`
    // returns the closed-channel error instead of waiting for a
    // timeout on a renderer that will never answer.
    disconnected.store(true, Ordering::Release);
    pending.lock().expect("pending lock").clear();
}

#[async_trait::async_trait]
impl SubagentTabHandle for GatedTabClient {
    fn tab_id(&self) -> TabId {
        self.tab_id
    }

    /// Ask the renderer for the `SemanticDiff` since `since_epoch`.
    /// The outer `Err` is a transport/RPC failure; the inner `Err`
    /// (`DiffError::EpochExpired`) means the ring evicted that epoch
    /// and the caller must fall back to a full snapshot.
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
    > {
        match self
            .send_request(ShellToRenderer::DiffSemanticTree {
                since,
                since_navigation,
            })
            .await?
        {
            RendererToShell::SemanticDiff {
                diff,
                destination,
                destination_navigation,
            } => Ok((diff, destination, destination_navigation)),
            other => Err(format!(
                "unexpected IPC response to DiffSemanticTree: {other:?}"
            )),
        }
    }

    async fn snapshot(&self, viewport_only: bool) -> Result<ObservationEnvelope, String> {
        match self
            .send_request(ShellToRenderer::GetSemanticTree {
                viewport_only,
                max_nodes: 512,
            })
            .await?
        {
            // The reader loop already published this tree
            // through the single monotonic path before
            // resolving the RPC (Dot P2-02); republishing here
            // could roll the live pair back behind a push that
            // arrived in between.
            // Snapshot and navigation identity come from
            // this one response (Dot P2-01 on PR #93): no
            // separate re-read can pair old nodes with a
            // newer same-URL reload.
            RendererToShell::SemanticTree {
                observed,
                navigation_id,
            } => Ok(ObservationEnvelope {
                observed,
                navigation_id,
            }),
            other => Err(format!(
                "unexpected IPC response to GetSemanticTree: {other:?}"
            )),
        }
    }

    /// Send `CaptureViewport { include_som_boxes: true }` and return a
    /// base64-encoded PNG of the viewport frame. Pixel bytes live in shared
    /// memory (`ShmFrameDescriptor` carries only an shm key): when
    /// `shm_dir` is configured, the `<shm_key>.rgba` file is read and
    /// encoded as an 8-bit RGBA PNG in memory (pure `png` crate — no wgpu
    /// or compositor dependency in `ai_bridge`). When `shm_dir` is `None`
    /// (pure mock tests without disk SHM), fall back to the base64-encoded
    /// JSON frame descriptor so `ipc_subagent_e2e` passes unchanged.
    async fn capture_som_png_base64(&self) -> Result<String, String> {
        match self
            .send_request(ShellToRenderer::CaptureViewport {
                include_som_boxes: true,
            })
            .await?
        {
            RendererToShell::ViewportCaptured {
                frame,
                epoch,
                layout_epoch,
                som_boxes,
            } => {
                // No republication here either (Dot P2-02): the
                // reader handled the epoch pair when the frame
                // arrived.
                let _ = (epoch, layout_epoch);
                let Some(shm_dir) = &self.shm_dir else {
                    let descriptor = serde_json::json!({
                        "shm_key": frame.shm_key,
                        "width": frame.width,
                        "height": frame.height,
                        "byte_len": frame.byte_len,
                        "stride": frame.stride,
                        "epoch": epoch.0,
                        "som_boxes": som_boxes.len(),
                    });
                    return Ok(BASE64.encode(descriptor.to_string().as_bytes()));
                };
                if frame.width == 0 || frame.height == 0 {
                    return Err("ViewportCaptured frame has zero width or height".to_string());
                }
                let rgba_path = shm_dir.join(format!("{}.rgba", frame.shm_key));
                let rgba = std::fs::read(&rgba_path).map_err(|err| {
                    format!("failed to read shm frame {}: {err}", rgba_path.display())
                })?;
                if rgba.len() != frame.byte_len {
                    return Err(format!(
                        "shm frame byte length mismatch: descriptor byte_len {}, file {}",
                        frame.byte_len,
                        rgba.len()
                    ));
                }
                // Tighten rows to width*4 bytes per row when the renderer
                // stride carries padding; the renderer currently writes
                // stride == width*4, so this is normally a no-op copy.
                let row_len = (frame.width as usize) * 4;
                let stride = frame.stride as usize;
                let tight: Vec<u8> = if stride == row_len {
                    rgba
                } else if stride > row_len {
                    let mut out = Vec::with_capacity(row_len * frame.height as usize);
                    for row in rgba.chunks_exact(stride).take(frame.height as usize) {
                        out.extend_from_slice(&row[..row_len]);
                    }
                    out
                } else {
                    return Err(format!(
                        "shm frame stride {} is smaller than row length {row_len}",
                        frame.stride
                    ));
                };
                let mut png_bytes = Vec::new();
                {
                    let mut encoder = png::Encoder::new(&mut png_bytes, frame.width, frame.height);
                    encoder.set_color(png::ColorType::Rgba);
                    encoder.set_depth(png::BitDepth::Eight);
                    let mut writer = encoder
                        .write_header()
                        .map_err(|err| format!("png header write failed: {err}"))?;
                    writer
                        .write_image_data(&tight)
                        .map_err(|err| format!("png image write failed: {err}"))?;
                }
                Ok(BASE64.encode(&png_bytes))
            }
            other => Err(format!(
                "unexpected IPC response to CaptureViewport: {other:?}"
            )),
        }
    }

    async fn navigate(
        &self,
        policy: &mut PolicyEngine,
        url: &str,
    ) -> Result<ObservationEnvelope, String> {
        self.reset_page_traversal_chain();
        // Capture the dispatcher-approved message; it is only written to the
        // wire after dispatch returns Ok (denied/rejected => never sent).
        let pending_msg: Arc<StdMutex<Option<ShellToRenderer>>> = Arc::new(StdMutex::new(None));
        let pending_msg_for_hook = Arc::clone(&pending_msg);
        let live_rx = self.snapshot_rx.clone();
        policy.set_audit_context(self.audit.clone(), self.approver);
        dispatch::dispatch_gated_navigate(
            policy,
            url.to_string(),
            &live_rx,
            &self.modal_tx,
            move |msg| {
                *pending_msg_for_hook.lock().expect("pending msg lock") = Some(msg);
            },
        )
        .await
        .map_err(|err| err.to_string())?;
        let msg = pending_msg
            .lock()
            .expect("pending msg lock")
            .take()
            .ok_or_else(|| {
                "dispatch approved navigation but produced no IPC message".to_string()
            })?;
        match self.send_request(msg).await? {
            RendererToShell::NavigationCommitted { .. } => self.snapshot(true).await,
            // ADR-0082: a failed fetch is answered
            // explicitly — never a hang, never a
            // silent stay on the old document.
            RendererToShell::NavigationFailed => {
                Err("renderer failed to fetch the navigation target".to_string())
            }
            other => Err(format!("unexpected IPC response to Navigate: {other:?}")),
        }
    }

    async fn go_back(&self, policy: &mut PolicyEngine) -> Result<ObservationEnvelope, String> {
        // Inherent gated method (ADR-0082).
        GatedTabClient::go_back(self, policy).await
    }

    async fn go_forward(&self, policy: &mut PolicyEngine) -> Result<ObservationEnvelope, String> {
        GatedTabClient::go_forward(self, policy).await
    }

    async fn reload(&self, policy: &mut PolicyEngine) -> Result<ObservationEnvelope, String> {
        GatedTabClient::reload(self, policy, false).await
    }

    async fn pump_page_history_traversals(
        &self,
        policy: &mut PolicyEngine,
    ) -> Result<Option<ObservationEnvelope>, String> {
        GatedTabClient::pump_page_history_traversals(self, policy).await
    }

    async fn execute_gated_action(
        &self,
        policy: &mut PolicyEngine,
        expected: SnapshotEpochs,
        action: AgentAction,
    ) -> Result<ObservationEnvelope, String> {
        self.reset_page_traversal_chain();
        let pending_msg: Arc<StdMutex<Option<ShellToRenderer>>> = Arc::new(StdMutex::new(None));
        let pending_msg_for_hook = Arc::clone(&pending_msg);
        let live_rx = self.snapshot_rx.clone();
        policy.set_audit_context(self.audit.clone(), self.approver);
        dispatch::dispatch_gated_action_epochs(
            policy,
            expected,
            action,
            &live_rx,
            &self.modal_tx,
            move |msg| {
                *pending_msg_for_hook.lock().expect("pending msg lock") = Some(msg);
            },
        )
        .await
        .map_err(|err| err.to_string())?;
        let msg = pending_msg
            .lock()
            .expect("pending msg lock")
            .take()
            .ok_or_else(|| "dispatch approved action but produced no IPC message".to_string())?;
        match self.send_request(msg).await? {
            RendererToShell::ActionResult(result) => match result {
                // ADR-0089: the action ran but its
                // navigation did not commit. Surface an
                // explicit failure — never a success
                // snapshot of the old document, which
                // reads as a silent no-op click. Completion
                // is unknown: a submission may already have
                // been processed server-side even though the
                // document is unchanged, so automatic retry
                // could double-submit. No URL or
                // page-derived text in the message.
                Ok(outcome) if outcome.navigation == NavigationOutcome::Failed => Err(
                    "navigation failed: the action executed but its destination \
                     could not be fetched; completion is unknown and a submission \
                     may already have succeeded on the server even though the \
                     document is unchanged; do not retry automatically — verify \
                     the outcome and re-observe before any retry"
                        .to_string(),
                ),
                Ok(_outcome) => self.snapshot(true).await,
                Err(action_err) => Err(format!("renderer rejected action: {action_err:?}")),
            },
            other => Err(format!(
                "unexpected IPC response to PerformAction: {other:?}"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ipc_proto::types::{AgentNodeId, Rect, SemanticNode, SemanticRole, VisibilityState};

    fn observed(dom: u64, layout: u64, valid: bool) -> ObservedSnapshot {
        ObservedSnapshot {
            content_valid: valid,
            readonly_nodes: Vec::new(),
            form_actions: Vec::new(),
            form_post_bodies: Vec::new(),
            form_post_field_lens: Vec::new(),
            link_destinations: Vec::new(),
            layout_epoch: LayoutPaintEpoch(layout),
            snapshot: SemanticSnapshot {
                epoch: DomEpoch(dom),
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
                    visibility: VisibilityState::Visible,
                    interactive: true,
                    disabled: false,
                    focused: false,
                    checked: None,
                    actionable: true,
                    occluded_by: None,
                }],
                has_opaque_canvas_or_webgl: false,
            },
        }
    }

    #[test]
    fn publish_observed_older_pair_never_rolls_back() {
        // Dot P2-02: a delayed duplicate (either half older)
        // must not roll the live pair back after a human
        // scroll advanced it.
        let (tx, rx) = watch::channel(observed(3, 7, true));
        publish_observed(&tx, observed(3, 6, true));
        publish_observed(&tx, observed(2, 9, true));
        let live = rx.borrow();
        assert_eq!(live.epochs().dom, DomEpoch(3));
        assert_eq!(live.epochs().layout, LayoutPaintEpoch(7));
        assert!(live.content_valid);
        assert_eq!(live.snapshot.nodes.len(), 1);
    }

    #[test]
    fn invalidate_observed_clears_content_at_new_pair() {
        // Dot P2-01: an epoch-advance notification clears
        // nodes/geometry instead of relabeling them.
        let (tx, rx) = watch::channel(observed(3, 7, true));
        invalidate_observed(&tx, DomEpoch(3), LayoutPaintEpoch(8), None);
        let live = rx.borrow();
        assert_eq!(live.epochs().layout, LayoutPaintEpoch(8));
        assert!(!live.content_valid);
        assert!(live.snapshot.nodes.is_empty());
        assert_eq!(live.snapshot.viewport.width, 0.0);
        assert!(live.snapshot.url.is_empty());
        drop(live);
        // A fresh tree at the same pair restores validity; a
        // delayed invalidation at that pair cannot undo it.
        publish_observed(&tx, observed(3, 8, true));
        invalidate_observed(&tx, DomEpoch(3), LayoutPaintEpoch(8), None);
        let live = rx.borrow();
        assert!(live.content_valid);
        assert_eq!(live.snapshot.nodes.len(), 1);
    }
    #[test]
    fn capture_binding_rejects_unbound_reply() {
        use ipc_proto::messages::CapturedFramePng;
        use ipc_proto::types::{FrameOrigin, FrameProvenance, OriginSet, TaintFlags};
        let primary = FrameOrigin::Tuple("https://bank.example".into());
        let reply = |vw: u32, vh: u32, w: u32, h: u32, epoch: u64| ProvenancedCapture {
            capture: CapturedFramePng {
                sha256: String::new(),
                png: Vec::new(),
                width: w,
                height: h,
                epoch: DomEpoch(epoch),
            },
            provenance: FrameProvenance {
                dom_epoch: DomEpoch(epoch),
                layout_paint_epoch: LayoutPaintEpoch(2),
                origin_set: OriginSet::canonical(vec![primary.clone()]),
                primary_origin: primary.clone(),
                taint_flags: TaintFlags::NONE,
                redacted_regions: Vec::new(),
                viewport_width: vw,
                viewport_height: vh,
            },
        };
        let expected = SnapshotEpochs {
            dom: DomEpoch(1),
            layout: LayoutPaintEpoch(2),
        };
        // Exact binding at scale 2 passes.
        assert!(
            verify_capture_binding(&reply(800, 600, 1600, 1200, 1), expected, 800, 600, 2.0)
                .is_ok()
        );
        // Provenance viewport swapped.
        assert!(
            verify_capture_binding(&reply(400, 600, 1600, 1200, 1), expected, 800, 600, 2.0)
                .is_err()
        );
        // PNG dimensions not viewport*scale.
        assert!(
            verify_capture_binding(&reply(800, 600, 800, 600, 1), expected, 800, 600, 2.0).is_err()
        );
        assert!(
            verify_capture_binding(&reply(800, 600, 1600, 1199, 1), expected, 800, 600, 2.0)
                .is_err()
        );
        // Raw capture epoch not the requested epoch.
        assert!(
            verify_capture_binding(&reply(800, 600, 1600, 1200, 9), expected, 800, 600, 2.0)
                .is_err()
        );
    }

    /// Mock renderer: records request ids in wire order and
    /// answers each RPC with `NavigationFailed`.
    async fn mock_renderer(mut stream: TcpStream, seen: Arc<StdMutex<Vec<u64>>>, reply: bool) {
        use ipc_proto::framing::read_frame;
        loop {
            let env: IpcEnvelope<ShellToRenderer> = match read_frame(&mut stream).await {
                Ok(env) => env,
                Err(_) => break,
            };
            if let Some(id) = env.request_id {
                seen.lock().expect("seen lock").push(id.0);
                if reply {
                    let response = IpcEnvelope {
                        tab_id: env.tab_id,
                        request_id: Some(id),
                        payload: RendererToShell::NavigationFailed,
                    };
                    if write_frame(&mut stream, &response).await.is_err() {
                        break;
                    }
                }
            }
        }
    }

    async fn connected_client(reply: bool) -> (Arc<GatedTabClient>, Arc<StdMutex<Vec<u64>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let seen_mock = Arc::clone(&seen);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            mock_renderer(stream, seen_mock, reply).await;
        });
        let stream = TcpStream::connect(addr).await.expect("connect");
        let (modal_tx, _modal_rx) = mpsc::channel::<ModalPrompt>(1);
        // Leak the modal receiver for the test's lifetime is
        // unnecessary: the client only sends on it for gated
        // actions, which these tests never issue.
        let client = GatedTabClient::new(stream, TabId(3), modal_tx, None);
        (Arc::new(client), seen)
    }

    #[tokio::test]
    async fn parallel_rpc_ids_arrive_in_allocation_order() {
        // Dot #166 loop1 P2: id allocation is serialized with
        // the wire write, so parallel callers can never put a
        // later id on the wire before an earlier one (which
        // the renderer's replay guard would drop).
        let (client, seen) = connected_client(true).await;
        let mut tasks = Vec::new();
        for _ in 0..32 {
            let client = Arc::clone(&client);
            tasks.push(tokio::spawn(async move {
                client
                    .send_request(ShellToRenderer::PeekHistory {
                        direction: HistoryDirection::Back,
                    })
                    .await
            }));
        }
        for task in tasks {
            let result = task.await.expect("task");
            assert!(matches!(result, Ok(RendererToShell::NavigationFailed)));
        }
        let seen = seen.lock().expect("seen lock").clone();
        assert_eq!(seen.len(), 32);
        assert!(
            seen.windows(2).all(|pair| pair[0] < pair[1]),
            "wire ids must be strictly increasing: {seen:?}"
        );
        assert!(client.pending.lock().expect("pending lock").is_empty());
    }

    #[tokio::test]
    async fn cancelled_rpc_releases_pending_waiter() {
        // Dot #166 loop1 P2: dropping the send_request future
        // mid-wait (caller cancellation) must remove the
        // waiter, not leak pending quota on a healthy idle
        // connection. The mock never replies.
        let (client, _seen) = connected_client(false).await;
        let client_task = Arc::clone(&client);
        let task = tokio::spawn(async move {
            client_task
                .send_request(ShellToRenderer::PeekHistory {
                    direction: HistoryDirection::Back,
                })
                .await
        });
        // Wait until the waiter is registered, then cancel.
        for _ in 0..100 {
            if !client.pending.lock().expect("pending lock").is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(client.pending.lock().expect("pending lock").len(), 1);
        task.abort();
        let _ = task.await;
        assert!(
            client.pending.lock().expect("pending lock").is_empty(),
            "cancelled RPC must release its pending waiter"
        );
        assert!(!client.is_disconnected());
    }

    #[tokio::test]
    async fn admission_bounds_queued_and_registered_rpcs() {
        // Dot #166 loop3 P2: admission is taken before the
        // owner task spawns/queues, so work past
        // MAX_PENDING_RPCS fails closed instead of queueing
        // unbounded payload-carrying tasks behind the writer.
        let (client, _seen) = connected_client(false).await;
        let mut tasks = Vec::new();
        for _ in 0..MAX_PENDING_RPCS {
            let client = Arc::clone(&client);
            tasks.push(tokio::spawn(async move {
                client
                    .send_request(ShellToRenderer::PeekHistory {
                        direction: HistoryDirection::Back,
                    })
                    .await
            }));
        }
        for _ in 0..200 {
            if client.pending.lock().expect("pending lock").len() == MAX_PENDING_RPCS {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            client.pending.lock().expect("pending lock").len(),
            MAX_PENDING_RPCS
        );
        let overflow = client
            .send_request(ShellToRenderer::PeekHistory {
                direction: HistoryDirection::Back,
            })
            .await;
        assert!(
            matches!(&overflow, Err(e) if e.contains("limit reached")),
            "rpc past admission cap must fail closed: {overflow:?}"
        );
        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            let _ = task.await;
        }
        assert!(client.pending.lock().expect("pending lock").is_empty());
        assert_eq!(client.rpc_admission.available_permits(), MAX_PENDING_RPCS);
    }

    #[tokio::test]
    async fn cancelled_queued_rpc_never_reaches_wire() {
        // Dot #166 loop3 P2: a caller cancelled while its
        // owner task is still queued behind the writer lock
        // must be abandoned before the frame starts.
        let (client, seen) = connected_client(true).await;
        let writer = client.write_half.lock().await;
        let client_task = Arc::clone(&client);
        let task = tokio::spawn(async move {
            client_task
                .send_request(ShellToRenderer::PeekHistory {
                    direction: HistoryDirection::Back,
                })
                .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        task.abort();
        let _ = task.await;
        drop(writer);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            seen.lock().expect("seen lock").is_empty(),
            "cancelled queued rpc must not write a frame"
        );
        assert!(client.pending.lock().expect("pending lock").is_empty());
        assert_eq!(client.rpc_admission.available_permits(), MAX_PENDING_RPCS);
        assert!(!client.is_disconnected());
    }

    #[tokio::test]
    async fn unconsumed_handoff_guard_releases_waiter() {
        // Dot #166 loop3 P2: the guard travels with the
        // result_tx handoff from registration, so dropping
        // an unconsumed (guard, rx) tuple removes the waiter
        // and releases the admission permit.
        let (client, _seen) = connected_client(false).await;
        let permit = Arc::clone(&client.rpc_admission)
            .try_acquire_owned()
            .expect("permit");
        let id = RequestId(999);
        let (tx, rx) = oneshot::channel::<RendererToShell>();
        client.pending.lock().expect("pending lock").insert(id, tx);
        let handoff = (
            PendingGuard {
                pending: Arc::clone(&client.pending),
                id,
                _permit: permit,
            },
            rx,
        );
        drop(handoff);
        assert!(client.pending.lock().expect("pending lock").is_empty());
        assert_eq!(client.rpc_admission.available_permits(), MAX_PENDING_RPCS);
    }

    /// Writer stub that never accepts bytes: a renderer that
    /// stopped draining its socket.
    struct PendingWriter;

    impl AsyncWrite for PendingWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Pending
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn peek_envelope() -> IpcEnvelope<ShellToRenderer> {
        IpcEnvelope {
            tab_id: TabId(3),
            request_id: Some(RequestId(1)),
            payload: ShellToRenderer::PeekHistory {
                direction: HistoryDirection::Back,
            },
        }
    }

    #[tokio::test]
    async fn cancelled_write_retires_connection() {
        // Dot #166 loop2 P2: cancelling during the write
        // phase must not leave a half-usable stream — the
        // retire guard marks the client disconnected.
        let disconnected = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&disconnected);
        let task = tokio::spawn(async move {
            let mut writer = PendingWriter;
            write_frame_or_retire(
                &mut writer,
                &peek_envelope(),
                &flag,
                Duration::from_secs(60),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        task.abort();
        let _ = task.await;
        assert!(
            disconnected.load(Ordering::Acquire),
            "cancelled write must retire the connection"
        );
    }

    #[tokio::test]
    async fn write_timeout_retires_connection() {
        // The writer lock/write has a deadline even when the
        // peer never drains: timeout retires the connection
        // instead of holding the lock forever.
        let disconnected = AtomicBool::new(false);
        let mut writer = PendingWriter;
        let result = write_frame_or_retire(
            &mut writer,
            &peek_envelope(),
            &disconnected,
            Duration::from_millis(20),
        )
        .await;
        assert!(result.is_err());
        assert!(disconnected.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn successful_write_does_not_retire_connection() {
        let disconnected = AtomicBool::new(false);
        let mut buf: Vec<u8> = Vec::new();
        let result = write_frame_or_retire(
            &mut buf,
            &peek_envelope(),
            &disconnected,
            Duration::from_secs(5),
        )
        .await;
        assert!(result.is_ok());
        assert!(!disconnected.load(Ordering::Acquire));
        assert!(!buf.is_empty());
    }
}
