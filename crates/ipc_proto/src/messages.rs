use crate::types::{
    AgentNodeId, DomEpoch, FrameProvenance, LayoutPaintEpoch, NavigationId, ObservedSnapshot, Rect,
    RequestId, SemanticDiff, ShmFrameDescriptor, SnapshotEpochs, TabId, TaintedText,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcEnvelope<P> {
    pub tab_id: TabId,
    pub request_id: Option<RequestId>,
    pub payload: P,
}

/// Redirect-hop re-gating contract (ADR-0084): the
/// shell PolicyEngine issues this with every
/// navigation-capable IPC message, and the renderer
/// net client validates every 3xx hop against it
/// before following. A hop may land only on the
/// initial (policy-approved) destination origin or
/// an `approved_origins` entry (from/task/allowed);
/// `blocked_origins` hard-deny even then, a
/// `restricted_origin` pins every hop to that exact
/// origin, userinfo and non-http(s) hops refuse, and
/// a cross-origin hop whose query exceeds
/// `max_unconfirmed_query_len` refuses as suspected
/// exfiltration. Origins are canonical ASCII
/// serializations; no page text rides this struct.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct NavigationGate {
    pub blocked_origins: Vec<String>,
    pub approved_origins: Vec<String>,
    pub restricted_origin: Option<String>,
    pub from_origin: Option<String>,
    pub max_unconfirmed_query_len: usize,
}

impl NavigationGate {
    /// Gate for human-initiated navigation before any
    /// shell policy message: no blocked/approved sets,
    /// hops must stay on the initial origin.
    pub fn same_origin_only() -> Self {
        Self {
            max_unconfirmed_query_len: 256,
            ..Self::default()
        }
    }
}

/// Privileged Shell / AI Bridge -> Sandboxed Tab Renderer
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ShellToRenderer {
    // --- Lifecycle & Navigation ---
    Navigate {
        url: String,
        gate: NavigationGate,
    },
    /// Re-fetch the displayed document. Bound to the
    /// exact URL + navigation policy evaluated (Dot
    /// #107 loop1 P1): after a Back whose entry
    /// redirected A -> B, the displayed document is B
    /// while the history entry still names A — the
    /// renderer must fetch the evaluated B, never the
    /// entry's A, and refuse when the navigation moved
    /// since evaluation.
    Reload {
        bypass_cache: bool,
        expected_url: String,
        expected_navigation: NavigationId,
        gate: NavigationGate,
    },
    /// Reveal the exact history entry a traversal
    /// would land on, without moving (ADR-0082): the
    /// shell policy-gates that target before any
    /// GoBack/GoForward is sent.
    PeekHistory {
        direction: HistoryDirection,
    },
    /// Traverse back. `expected_target` is the URL
    /// policy approved from `PeekHistory`; the
    /// renderer refuses to move (answers with the
    /// current document) when history changed since
    /// the peek, so approval cannot be retargeted.
    GoBack {
        expected_target: Option<String>,
        /// Whether the peeked entry shares the live
        /// document (ADR-0088): bound like the URL so a
        /// same-URL entry of the other kind cannot be
        /// substituted between peek and traversal. A
        /// mismatch refuses to move (fail-closed); the
        /// policy gate is identical either way — a
        /// same-document traversal never bypasses it.
        expected_same_document: bool,
        gate: NavigationGate,
    },
    GoForward {
        expected_target: Option<String>,
        expected_same_document: bool,
        gate: NavigationGate,
    },
    ResizeViewport {
        width: u32,
        height: u32,
        scale_factor: f32,
    },
    Shutdown,

    // --- Human Input Passthrough ---
    HumanPointerMove {
        x: f32,
        y: f32,
    },
    HumanPointerClick {
        x: f32,
        y: f32,
        button: MouseButton,
    },
    HumanKeyInput {
        key: String,
        modifiers: u8,
    },
    HumanScroll {
        /// Pointer position in viewport space (PR5): the
        /// renderer hit-tests the scrollable container under
        /// the pointer and scrolls it before the document.
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
    },

    // --- AI Observation ---
    GetSemanticTree {
        viewport_only: bool,
        max_nodes: u32,
    },
    DiffSemanticTree {
        /// Full epoch pair of the observation the diff is
        /// based on (Dot P2-03 on PR #86).
        since: SnapshotEpochs,
        /// Navigation identity of that observation
        /// (ADR-0075): a base from a previous navigation
        /// is refused, never diffed against the new
        /// document's reallocated node ids.
        since_navigation: NavigationId,
    },
    CaptureViewport {
        /// When true, renderer returns bounding boxes for GPU Set-of-Mark badges.
        include_som_boxes: bool,
    },
    /// Deterministic headless capture (PR #73): renderer
    /// rasterizes the current document at the requested
    /// viewport/scale and replies with metadata-free PNG
    /// bytes. Policy-gated in ai_bridge like an agent action;
    /// `expected_epoch` must match the renderer's epoch or
    /// the capture is rejected as stale (no silent capture
    /// of a mutated page).
    CaptureFramePng {
        expected_epoch: DomEpoch,
        /// Layout/paint epoch the observation was taken at
        /// (ADR-0070): a scroll/resize/reflow since then
        /// rejects the capture as stale, DOM unchanged or not.
        expected_layout_epoch: LayoutPaintEpoch,
        viewport_width: u32,
        viewport_height: u32,
        scale: f32,
    },
    WaitForNetworkIdle {
        quiet_window_ms: u32,
        timeout_ms: u32,
    },

    // --- AI Execution (already policy-approved in browser_shell) ---
    PerformAction {
        expected_epoch: DomEpoch,
        /// Layout/paint epoch the action snapshot was taken
        /// at (ADR-0070), verified together with
        /// `expected_epoch` in policy and again in the
        /// renderer: a scroll without a DOM mutation still
        /// invalidates the action.
        expected_layout_epoch: LayoutPaintEpoch,
        action: AgentAction,
        /// Redirect gate for any navigation this
        /// action triggers (link click, form submit,
        /// Enter): hops re-validated per ADR-0084.
        gate: NavigationGate,
    },
    /// Policy-approved page navigation, bound to the originating commit.
    PageNavigate {
        url: String,
        kind: PageNavigationKind,
        expected_navigation: NavigationId,
        expected_epoch: DomEpoch,
        expected_layout_epoch: LayoutPaintEpoch,
        gate: NavigationGate,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PageNavigationKind {
    Assign,
    Href,
}

impl PageNavigationKind {
    pub fn action_kind(self) -> &'static str {
        match self {
            Self::Assign => "page_location_assign",
            Self::Href => "page_location_href",
        }
    }
}

/// Shared cap for session-history and page navigation URLs.
pub const MAX_HISTORY_URL_BYTES: usize = 8192;

/// Structural validation only; this does not authorize a network request.
pub fn valid_page_navigation_target(url: &url::Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.as_str().len() <= MAX_HISTORY_URL_BYTES
}

/// Session-history traversal direction (ADR-0082).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryDirection {
    Back,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AgentAction {
    Click {
        node_id: AgentNodeId,
        button: MouseButton,
    },
    TypeText {
        node_id: AgentNodeId,
        text: String,
        clear_first: bool,
        press_enter: bool,
    },
    SelectOption {
        node_id: AgentNodeId,
        option_value: String,
    },
    ScrollToNode {
        node_id: AgentNodeId,
    },
    /// Scroll a node into view with explicit block/inline
    /// alignment (ADR-0083), mirroring DOM
    /// `scrollIntoView({block, inline})`: nested scroll
    /// containers align innermost-first, then the
    /// document. Policy parity with `ScrollToNode`
    /// (password hard-deny, occlusion allowed, epoch-pair
    /// bound); the renderer refuses hidden/password
    /// targets, leaves fixed boxes alone, and never
    /// changes focus. `ScrollToNode` stays the minimal
    /// nearest-edge reveal.
    ScrollIntoView {
        node_id: AgentNodeId,
        block: ScrollAlignment,
        inline: ScrollAlignment,
    },
    ScrollBy {
        delta_x: f32,
        delta_y: f32,
    },
    /// Scroll one overflow scroll container by pixel deltas
    /// (PR5). The target may be a plain container surfaced
    /// with a synthetic agent id / `GenericInteractive`
    /// role; the renderer clamps the offset to the
    /// container's content extent and advances the epoch.
    ScrollContainer {
        node_id: AgentNodeId,
        delta_x: f32,
        delta_y: f32,
    },
    Focus {
        node_id: AgentNodeId,
    },
    /// Deterministic keyboard action (ADR-0081): acts on
    /// the currently focused node (Tab/Shift+Tab move
    /// focus in sequential focus order, Enter activates /
    /// submits, Escape dismisses/blurs). No node id is
    /// carried: the focused node at the observed epoch
    /// pair is the target, policy-bound before IPC and
    /// re-checked in the renderer (password hard-deny).
    PressKey {
        key: KeyboardKey,
    },
}

/// Alignment of a scrolled-into-view target inside each
/// scroll container / the viewport (ADR-0083), mirroring
/// the DOM `ScrollLogicalPosition` values. `Nearest` is
/// the minimal reveal: no movement when already fully
/// visible on that axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScrollAlignment {
    Start,
    Center,
    End,
    #[default]
    Nearest,
}

impl ScrollAlignment {
    /// Parse the agent-tool / corpus spelling.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "start" => Some(Self::Start),
            "center" => Some(Self::Center),
            "end" => Some(Self::End),
            "nearest" => Some(Self::Nearest),
            _ => None,
        }
    }
}

/// The only keys an agent may press (ADR-0081). Arbitrary
/// key/text injection stays out of the action contract:
/// typing goes through `TypeText` with its own policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyboardKey {
    Tab,
    ShiftTab,
    Enter,
    Escape,
    /// ADR-0090: activates button/checkbox/radio,
    /// advances a focused select; never inserts text
    /// and never activates a link.
    Space,
}

impl KeyboardKey {
    /// DOM `KeyboardEvent.key` value for this key.
    pub fn dom_key(self) -> &'static str {
        match self {
            KeyboardKey::Tab | KeyboardKey::ShiftTab => "Tab",
            KeyboardKey::Enter => "Enter",
            KeyboardKey::Escape => "Escape",
            KeyboardKey::Space => " ",
        }
    }
    pub fn shift(self) -> bool {
        matches!(self, KeyboardKey::ShiftTab)
    }
}

/// Sandboxed Tab Renderer -> Privileged Shell / AI Bridge
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RendererToShell {
    // --- RPC Responses (paired with RequestId) ---
    SemanticTree {
        observed: ObservedSnapshot,
        /// Navigation identity the tree was extracted in
        /// (ADR-0075), beside the pinned snapshot shape.
        navigation_id: NavigationId,
    },
    SemanticDiff {
        diff: Result<SemanticDiff, DiffError>,
        /// Epoch pair the diff lands on; the caller frames the
        /// diff only when this equals the pair of the
        /// observation it is about to present.
        destination: SnapshotEpochs,
        /// Navigation identity the diff lands in; must
        /// equal the presented observation's navigation.
        destination_navigation: NavigationId,
    },
    ActionResult(Result<ActionOutcome, ActionError>),
    ViewportCaptured {
        frame: ShmFrameDescriptor,
        epoch: DomEpoch,
        layout_epoch: LayoutPaintEpoch,
        /// Maps badge index -> (AgentNodeId, viewport Rect) for multimodal grounding.
        som_boxes: Vec<(AgentNodeId, Rect)>,
    },
    FramePngCapture(Result<ProvenancedCapture, CaptureError>),
    NetworkIdleReached {
        timed_out: bool,
        in_flight_requests: u32,
    },
    /// Answer to `PeekHistory` (ADR-0082): the entry
    /// a traversal would land on (`None` at the
    /// bound), bound to the navigation/epoch pair it
    /// was read at so a stale peek cannot gate a
    /// newer document's history.
    HistoryTarget {
        direction: HistoryDirection,
        url: Option<String>,
        /// The peeked entry shares the live document
        /// (ADR-0088): traversal will not fetch, will
        /// restore scroll and dispatch `popstate`. The
        /// shell policy-gates the URL identically and
        /// binds this flag into the traversal message;
        /// the entry's state never rides IPC.
        same_document: bool,
        navigation_id: NavigationId,
        epoch: DomEpoch,
        layout_epoch: LayoutPaintEpoch,
    },
    /// A `Navigate` fetch failed (ADR-0082): the RPC
    /// is answered explicitly instead of hanging
    /// until timeout or silently staying. Carries no
    /// URL/error text — page-derived strings never
    /// ride this reply.
    NavigationFailed,

    // --- Unsolicited Push Events (request_id = None) ---
    NavigationCommitted {
        url: String,
        title: TaintedText,
        epoch: DomEpoch,
        layout_epoch: LayoutPaintEpoch,
        /// Fresh identity for this navigation (ADR-0075);
        /// every prior observation/diff base is invalid.
        navigation_id: NavigationId,
    },
    DomEpochAdvanced {
        new_epoch: DomEpoch,
        layout_epoch: LayoutPaintEpoch,
        interactive_nodes_changed: bool,
    },
    /// Scroll/resize/reflow committed a new layout/paint
    /// epoch without mutating the DOM (ADR-0070). The DOM
    /// epoch is carried unchanged so receivers can refresh
    /// the live epoch pair atomically; any action snapshot
    /// taken at the previous layout epoch is now stale.
    LayoutPaintEpochAdvanced {
        epoch: DomEpoch,
        new_layout_epoch: LayoutPaintEpoch,
    },
    FramePresented {
        frame: ShmFrameDescriptor,
        epoch: DomEpoch,
        layout_epoch: LayoutPaintEpoch,
    },
    /// Emitted when the page exposes structured JSON over XHR/fetch for zero-scrape reading.
    StructuredApiIntercepted {
        url: String,
        status: u16,
        body_preview: TaintedText,
    },
    /// Page JS called `history.back()` / `forward()`
    /// (ADR-0091). Direction only — no URL, no state:
    /// the shell owner pumps this through the existing
    /// gated traversal (`PeekHistory` ->
    /// `evaluate_history_traversal` -> `GoBack` /
    /// `GoForward` with `expected_target` +
    /// `expected_same_document`), honouring it only
    /// when the peeked entry is same-document.
    /// `navigation_id` / `epoch` / `layout_epoch` bind
    /// the request to the commit it was queued in; a
    /// stale binding is dropped, never retargeted.
    /// Unsolicited push (`request_id = None`), emitted
    /// after that commit — never a synchronous
    /// renderer-local cursor move.
    PageHistoryTraversalRequested {
        direction: HistoryDirection,
        navigation_id: NavigationId,
        epoch: DomEpoch,
        layout_epoch: LayoutPaintEpoch,
    },
    /// Unsolicited page-authored destination; not permission to fetch.
    PageNavigationRequested {
        url: String,
        kind: PageNavigationKind,
        navigation_id: NavigationId,
        epoch: DomEpoch,
        layout_epoch: LayoutPaintEpoch,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionOutcome {
    pub new_epoch: DomEpoch,
    /// Layout/paint epoch after the action's relayout.
    /// Scroll actions advance only this half of the pair.
    pub new_layout_epoch: LayoutPaintEpoch,
    pub navigation: NavigationOutcome,
    pub focused_node: Option<AgentNodeId>,
}

/// What an action's page-requested navigation did
/// (ADR-0089). Tri-state, never a bool pair: a click
/// whose destination fetch failed must not read as a
/// plain non-navigating click (silent no-op), and a
/// committed navigation must not read as either.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NavigationOutcome {
    /// The action requested no navigation (ordinary
    /// click/type/scroll, or a handler prevented the
    /// default).
    NotTriggered,
    /// A navigation was requested and committed; the
    /// outcome epochs belong to the destination
    /// document. A fragment-only link click
    /// (ADR-0091) also commits here: same document,
    /// new same-document history entry, `hashchange`
    /// dispatched, NavigationId unchanged, no fetch.
    Committed,
    /// A navigation was requested but did not commit
    /// (destination fetch failed, a redirect hop or
    /// the navigation gate refused, or the over-cap
    /// POST backstop refused before sending). The
    /// action itself ran and its side effects are
    /// committed at the outcome epochs; the document
    /// and history are unchanged. Carries no URL or
    /// error text — page-derived strings never ride
    /// this reply. The shell must surface this as an
    /// explicit navigation-failed error, never as a
    /// success snapshot of the old document.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionError {
    /// Page mutated between observation and action; AI must re-fetch or diff the tree.
    StaleEpoch {
        expected: DomEpoch,
        actual: DomEpoch,
    },
    /// Layout/paint moved (scroll/resize/reflow) between
    /// observation and action, DOM unchanged or not; the
    /// agent must re-observe before acting (ADR-0070).
    StaleLayoutEpoch {
        expected: LayoutPaintEpoch,
        actual: LayoutPaintEpoch,
    },
    NodeNotFound(AgentNodeId),
    NodeNotInteractive(AgentNodeId),
    NodeOccluded {
        target: AgentNodeId,
        occluded_by: Option<AgentNodeId>,
    },
    NodeOffscreen(AgentNodeId),
    /// Target is display/visibility/aria-hidden or below
    /// the taint opacity floor at dispatch time (PR4
    /// actionability, renderer defense-in-depth).
    NodeHidden(AgentNodeId),
    /// Target is disabled at dispatch time.
    NodeDisabled(AgentNodeId),
    /// `TypeText` target is a readonly input/textarea at
    /// dispatch time (ADR-0073). Click/focus on the same
    /// node stay allowed; only typing is refused.
    NodeReadOnly(AgentNodeId),
    /// An overflow ancestor clips the target to nothing
    /// at dispatch time.
    NodeClipped(AgentNodeId),
    /// `ScrollContainer` target is not a scroll container
    /// (no `overflow: scroll|auto` axis), or the delta is
    /// not finite (PR5).
    NodeNotScrollable(AgentNodeId),
    SensitiveFieldBlocked(AgentNodeId),
    /// SelectOption value is not among the dropdown's options (issue #60).
    InvalidOption(AgentNodeId),
    /// Right/middle click is not implemented; never run the
    /// primary-click path for it (issue #61).
    UnsupportedMouseButton(AgentNodeId),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffError {
    /// Requested epoch was evicted from the renderer's ring buffer; caller must do full snapshot.
    EpochExpired { oldest_available: DomEpoch },
    /// The diff base belongs to a previous navigation
    /// (ADR-0075); node ids were reallocated, so the only
    /// honest answer is a full snapshot of the new document.
    NavigationChanged {
        base: NavigationId,
        current: NavigationId,
    },
}

/// A deterministic PNG capture reply (PR #73).
/// Shape is pinned by the append-only redteam suite,
/// which builds it literally; provenance therefore rides
/// beside it in [`ProvenancedCapture`] (the
/// `ObservedSnapshot` pattern, ADR-0070/0072) instead of
/// as a new field here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedFramePng {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// DomEpoch at capture time.
    pub epoch: DomEpoch,
    /// SHA-256 hex of the PNG bytes.
    pub sha256: String,
}

/// A capture reply with its frame provenance (ADR-0072):
/// the renderer computes both from the same layout tree
/// (tainted regions redacted before rasterization), and
/// `ai_bridge` policy-checks the provenance before the
/// frame reaches any agent consumer. This is an IPC
/// shape change: renderer and shell ship together, no
/// mixed-version compatibility is promised.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProvenancedCapture {
    pub capture: CapturedFramePng,
    pub provenance: FrameProvenance,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureError {
    /// Page mutated between observation and capture.
    StaleEpoch {
        expected: DomEpoch,
        actual: DomEpoch,
    },
    /// Layout/paint moved between observation and capture.
    StaleLayoutEpoch {
        expected: LayoutPaintEpoch,
        actual: LayoutPaintEpoch,
    },
    /// Viewport/scale outside the raster caps.
    ViewportOutOfBounds { width: u32, height: u32 },
    /// Provenance would exceed its caps (origins or
    /// redacted regions, ADR-0072): the capture is
    /// refused whole, never truncated or partially
    /// redacted.
    ProvenanceCapExceeded { origins: usize, regions: usize },
    /// Raster/PNG failure inside the renderer.
    RasterFailed(String),
}
