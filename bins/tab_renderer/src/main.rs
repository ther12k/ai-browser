mod raster;
mod sandbox;

use std::collections::HashMap;
use std::env;
use std::path::PathBuf;

use compositor::shm::ShmFrameStore;
use dom_css::{CssDiagnostics, Document};
use ipc_proto::framing::{read_frame_with_deadline, write_frame, FRAME_COMPLETION_DEADLINE};
use ipc_proto::limits::validate_shell_envelope;
use ipc_proto::messages::valid_page_navigation_target;
use ipc_proto::messages::{
    ActionError, ActionOutcome, AgentAction, CaptureError, CapturedFramePng, HistoryDirection,
    IpcEnvelope, MouseButton, NavigationGate, NavigationOutcome, ProvenancedCapture,
    RendererToShell, ScrollAlignment, ShellToRenderer,
};
use ipc_proto::types::{
    AgentNodeId, DomEpoch, FrameOrigin, FrameProvenance, LayoutPaintEpoch, NavigationId,
    ObservedSnapshot, OriginSet, Rect, RequestId, SemanticRole, SnapshotEpochs, TabId, TaintedText,
    MAX_FRAME_ORIGINS, MAX_REDACTED_REGIONS,
};
use js_runtime::{EventDispatchReport, JsEngine, JsRuntime, PendingPageRequest, SyntheticEvent};
use layout::actionability::{check_actionability_epochs, Actionability};
use layout::diff_ring::SemanticHistory;
use layout::paint_order::{
    build_paint_list, hit_test_topmost, interactive_ancestor, LayoutBoxId, LayoutTree,
};
use layout::semantic_extractor::{ExtractOptions, SemanticExtractor};
use layout::taint_filter::TaintFilterConfig;
use net::TabNetworkClient;
use tokio::io::AsyncWrite;
use tokio::net::TcpStream;

/// One session-history entry (ADR-0088). `state` is the
/// serialized JSON of a push/replace state (`None` = null);
/// it lives only in the renderer — never in a snapshot,
/// IPC message, or log. `same_document` marks entries that
/// share a document with a neighbour (a pushState chain);
/// `document_group` is the identity behind that relation,
/// because two separate chains can both be marked. `scroll`
/// is the offset the entry had when it was left (bug #54).
#[derive(Clone, PartialEq)]
struct NavEntry {
    url: String,
    state: Option<String>,
    /// Origin that minted `state` (Dot #120 loop1 P1):
    /// state is only ever exposed to a document of this
    /// exact origin. A traversal/reload fetch that
    /// redirects cross-origin lands with `history.state`
    /// null and the stored state is cleared, so one
    /// origin's state can never be read by another.
    state_origin: Option<String>,
    same_document: bool,
    document_group: u64,
    scroll: (f32, f32),
    container_scroll: HashMap<AgentNodeId, (f32, f32)>,
}

impl std::fmt::Debug for NavEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // State redacted to its length: entries must never
        // leak page state through a debug log/assert.
        f.debug_struct("NavEntry")
            .field("url", &self.url)
            .field("state_bytes", &self.state.as_ref().map(|s| s.len()))
            .field("state_origin", &self.state_origin)
            .field("same_document", &self.same_document)
            .field("document_group", &self.document_group)
            .field("scroll", &self.scroll)
            .field("container_scroll_count", &self.container_scroll.len())
            .finish()
    }
}

impl NavEntry {
    /// The state a document at `doc_url` may read: only
    /// the minting origin sees it (Dot #120 loop1 P1).
    fn state_for(&self, doc_url: &str) -> Option<String> {
        match (&self.state, &self.state_origin) {
            (Some(state), Some(owner)) if origin_of(doc_url).as_deref() == Some(owner) => {
                Some(state.clone())
            }
            _ => None,
        }
    }

    /// Drop state whose owner origin is not `doc_url`'s
    /// (cross-origin redirect landing): cleared, not
    /// merely hidden, so no later sync can resurrect it.
    fn clear_state_unless_owner(&mut self, doc_url: &str) {
        if self.state_for(doc_url).is_none() {
            self.state = None;
            self.state_origin = None;
        }
    }
}

/// Per-tab session history: a stack of entries with a
/// cursor. Seeded with "about:blank" at index 0, matching
/// the renderer's initial document. `push` truncates any
/// forward branch (the standard browser behaviour when
/// navigating after going back). Capped at
/// `MAX_HISTORY_ENTRIES`: the oldest non-current entries
/// evict first.
struct NavHistory {
    entries: Vec<NavEntry>,
    cursor: usize,
    next_group: u64,
}

impl NavHistory {
    fn new() -> Self {
        Self {
            entries: vec![NavEntry {
                url: "about:blank".to_string(),
                state: None,
                state_origin: None,
                same_document: false,
                document_group: 0,
                scroll: (0.0, 0.0),
                container_scroll: HashMap::new(),
            }],
            cursor: 0,
            next_group: 1,
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn cursor(&self) -> usize {
        self.cursor
    }

    fn current_entry(&self) -> &NavEntry {
        &self.entries[self.cursor]
    }

    /// Recompute the `same_document` chain marks: an entry
    /// is marked iff a neighbour shares its document group.
    fn refresh_chain_marks(&mut self) {
        for i in 0..self.entries.len() {
            let group = self.entries[i].document_group;
            self.entries[i].same_document = (i > 0 && self.entries[i - 1].document_group == group)
                || (i + 1 < self.entries.len() && self.entries[i + 1].document_group == group);
        }
    }

    /// Evict oldest entries past the cap. The cursor is at
    /// the newest entry after a push, so eviction never
    /// removes the current entry; the cursor shifts with
    /// the stack.
    fn enforce_cap(&mut self) {
        while self.entries.len() > js_runtime::MAX_HISTORY_ENTRIES {
            self.entries.remove(0);
            self.cursor = self.cursor.saturating_sub(1);
        }
        self.refresh_chain_marks();
    }

    /// Record a fetched document as a new entry in a fresh
    /// document group, truncating any forward branch.
    fn push(&mut self, url: String) {
        self.entries.truncate(self.cursor + 1);
        let group = self.next_group;
        self.next_group += 1;
        self.entries.push(NavEntry {
            url,
            state: None,
            state_origin: None,
            same_document: false,
            document_group: group,
            scroll: (0.0, 0.0),
            container_scroll: HashMap::new(),
        });
        self.cursor = self.entries.len() - 1;
        self.enforce_cap();
    }

    /// Record a `history.pushState` entry (ADR-0088): same
    /// document group as the current entry, forward branch
    /// truncated, scroll inherited (pushState does not
    /// scroll). Returns the entry's document group.
    fn push_same_document(
        &mut self,
        url: String,
        state: Option<String>,
        state_origin: Option<String>,
        scroll: (f32, f32),
    ) -> u64 {
        self.entries.truncate(self.cursor + 1);
        let group = self.entries[self.cursor].document_group;
        let container_scroll = self.current_entry().container_scroll.clone();
        self.entries.push(NavEntry {
            url,
            state,
            state_origin,
            same_document: true,
            document_group: group,
            scroll,
            container_scroll,
        });
        self.cursor = self.entries.len() - 1;
        self.enforce_cap();
        group
    }

    /// `history.replaceState`: swap the current entry's
    /// url/state in place; length, cursor, group, and
    /// scroll are unchanged.
    fn replace_current(
        &mut self,
        url: String,
        state: Option<String>,
        state_origin: Option<String>,
    ) {
        let entry = &mut self.entries[self.cursor];
        entry.url = url;
        entry.state = state;
        entry.state_origin = state_origin;
        self.refresh_chain_marks();
    }

    /// Record the live scroll offset on the current entry
    /// before leaving it (bug #54).
    fn save_current_scroll(
        &mut self,
        offset: (f32, f32),
        container_scroll: &HashMap<AgentNodeId, (f32, f32)>,
    ) {
        if let Some(entry) = self.entries.get_mut(self.cursor) {
            entry.scroll = offset;
            entry.container_scroll.clone_from(container_scroll);
        }
    }

    fn peek_back_entry(&self) -> Option<&NavEntry> {
        if self.cursor == 0 {
            None
        } else {
            Some(&self.entries[self.cursor - 1])
        }
    }

    fn peek_forward_entry(&self) -> Option<&NavEntry> {
        self.entries.get(self.cursor + 1)
    }

    fn go_back(&mut self) -> Option<&str> {
        if self.cursor == 0 {
            None
        } else {
            self.cursor -= 1;
            Some(&self.entries[self.cursor].url)
        }
    }

    fn go_forward(&mut self) -> Option<&str> {
        if self.cursor + 1 >= self.entries.len() {
            None
        } else {
            self.cursor += 1;
            Some(&self.entries[self.cursor].url)
        }
    }

    /// The entry `go_back` would move to, without moving the cursor.
    /// Traversal must only move the cursor after the navigation it
    /// targets has succeeded (Review 1/3 on PR #4); peeking lets the
    /// caller fetch first and commit the move afterwards, so a failed
    /// re-fetch can never leave Reload targeting a URL the displayed
    /// page never reached.
    #[cfg(test)]
    fn peek_back(&self) -> Option<&str> {
        self.peek_back_entry().map(|e| e.url.as_str())
    }

    /// The entry `go_forward` would move to, without moving
    /// the cursor. Same fetch-first-commit-later contract as `peek_back`.
    #[cfg(test)]
    fn peek_forward(&self) -> Option<&str> {
        self.peek_forward_entry().map(|e| e.url.as_str())
    }

    /// Test-only since Dot #107 loop1 P1: production
    /// Reload fetches the policy-bound document URL,
    /// never the history entry (pre-redirect) URL.
    #[cfg(test)]
    fn current(&self) -> &str {
        &self.entries[self.cursor].url
    }
}

/// Whether a `navigate_to` call records a new history entry (`Push`,
/// for Navigate / link clicks / form submits) or replays an existing
/// entry (`Traverse`, for GoBack / GoForward / Reload) so traversing
/// or reloading never corrupts the history stack.
#[derive(Clone, PartialEq)]
enum HistoryMode {
    Push,
    /// Replay an existing entry, restoring its saved scroll
    /// offset (bug #54). Reload passes the live offset, so a
    /// reload keeps the reader's place. `state` is the
    /// landed entry's serialized history state, synced into
    /// JS before inline scripts run (ADR-0088);
    /// `target_cursor` is where the cursor lands — applied
    /// inside `navigate_to` only after the fetch succeeds,
    /// so an inline-script pushState on the landed document
    /// truncates the correct forward branch.
    Traverse {
        restore_scroll: (f32, f32),
        state: Option<String>,
        /// Minting origin of `state`; honoured only when
        /// the fetch lands on that origin (redirects
        /// cross-origin land null, Dot #120 loop1 P1).
        state_origin: Option<String>,
        target_cursor: usize,
    },
}

/// Outcome of a human-takeover click/key that the main
/// loop must finish: either the mutation is already
/// committed (push epoch + frame), a navigation href
/// was requested (navigate; on failure commit + push),
/// or nothing happened (no push).
enum HumanOutcome {
    Committed,
    Navigation(NavigationRequest),
    Nothing,
}

/// A navigation the page requested (link click or
/// form submission, ADR-0085): a GET destination, or
/// a POST action plus its exact encoded body. The
/// body is internal only — never logged or sent
/// over IPC.
enum NavigationRequest {
    /// Link-click GET destination. A fragment-only
    /// destination commits a same-document entry +
    /// `hashchange` with no fetch (ADR-0091).
    Get(String),
    /// Form GET submission destination (ADR-0091):
    /// always a fetch, even when it resolves to the
    /// current URL ± fragment — a submission is a
    /// server round-trip, never a fragment entry.
    FormGet(String),
    Post {
        action: String,
        body: String,
    },
}

impl NavigationRequest {
    /// The request a dispatch report asks for, if
    /// any: a POST submission wins over a GET
    /// navigation (a submit reports exactly one),
    /// and an over-cap POST (`body: None`) requests
    /// nothing — refused before sending, document
    /// and epoch untouched by the refusal itself.
    fn from_report(report: &EventDispatchReport) -> Option<Self> {
        // An explicit page request queued by a handler
        // (assign/href/back/forward, ADR-0091/0094) wins
        // over the same dispatch's default link/form
        // navigation: honouring both would fetch the
        // default destination and then pump the queued
        // request against the landed document.
        if report.requested_traversal.is_some() || report.requested_page_navigation.is_some() {
            return None;
        }
        if let Some(submission) = &report.requested_form_post {
            return submission.body.clone().map(|body| NavigationRequest::Post {
                action: submission.destination.clone(),
                body,
            });
        }
        report.requested_navigation.clone().map(|href| {
            if report.requested_navigation_is_form {
                NavigationRequest::FormGet(href)
            } else {
                NavigationRequest::Get(href)
            }
        })
    }
}

/// True when `url` is an absolute http/https URL (the only schemes
/// the renderer fetches).
fn is_http_url(url: &str) -> bool {
    url::Url::parse(url).map(|u| matches!(u.scheme(), "http" | "https")) == Ok(true)
}

/// Serialized origin of an http/https URL, `None` for
/// opaque/other schemes. The owner key for history
/// state isolation (Dot #120 loop1 P1).
fn origin_of(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    matches!(parsed.scheme(), "http" | "https").then(|| parsed.origin().ascii_serialization())
}

/// Renderer backstop for the push/replace origin gate
/// (ADR-0088): `target` is absolute http/https, carries
/// no userinfo, and is same-origin with `current`.
fn same_origin_http_url(current: &str, target: &str) -> bool {
    let (Ok(base), Ok(joined)) = (url::Url::parse(current), url::Url::parse(target)) else {
        return false;
    };
    matches!(base.scheme(), "http" | "https")
        && matches!(joined.scheme(), "http" | "https")
        && joined.username().is_empty()
        && joined.password().is_none()
        && joined.origin() == base.origin()
}

/// The fragment of `url` (`None` when absent or
/// unparseable). An empty fragment (`.../#`) is
/// `Some("")`, distinct from absent for entry
/// identity even though `location.hash` reads both
/// as "".
fn fragment_of(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.fragment().map(str::to_string))
}

/// Decode percent escapes without treating `+` as a space. Invalid escapes
/// stay literal and invalid UTF-8 is replaced lossily.
fn decode_fragment(raw: &str) -> String {
    let mut decoded = Vec::with_capacity(raw.len());
    let mut bytes = raw.as_bytes();
    while let Some((&byte, rest)) = bytes.split_first() {
        if let [b'%', hi, lo, tail @ ..] = bytes {
            if let (Some(hi), Some(lo)) = ((*hi as char).to_digit(16), (*lo as char).to_digit(16)) {
                decoded.push((hi * 16 + lo) as u8);
                bytes = tail;
                continue;
            }
        }
        decoded.push(byte);
        bytes = rest;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// True when `target` differs from `current` only in
/// the fragment (ADR-0091): same scheme/authority/
/// path/query, http/https only, AND a fragment is
/// involved (present on either side). A fragment-only
/// link click commits a same-document entry and
/// dispatches `hashchange` instead of fetching the
/// same document again. The identical URL with no
/// fragment on either side is an ordinary link: it
/// keeps the normal fetch path (Dot #129 P2) — only
/// same-hash, hash-change, and clear-hash clicks are
/// fragment navigations.
fn fragment_only(current: &str, target: &str) -> bool {
    let (Ok(mut base), Ok(mut joined)) = (url::Url::parse(current), url::Url::parse(target)) else {
        return false;
    };
    if !matches!(base.scheme(), "http" | "https") || !matches!(joined.scheme(), "http" | "https") {
        return false;
    }
    if base.fragment().is_none() && joined.fragment().is_none() {
        return false;
    }
    base.set_fragment(None);
    joined.set_fragment(None);
    base == joined
}

/// Preconditions the focus target must still satisfy
/// after a blur handler runs (ADR-0075), mirroring the
/// main action's validation spec.
/// Complete policy-relevant activation identity
/// (Dot #105 loop2 P2): everything Enter approval was
/// granted for — tag/role, accessible name, href/type/
/// name/value/checked/disabled, submit overrides, and
/// the enclosing form (identity, action/method, and a
/// fingerprint of its submittable fields). A keydown /
/// click / submit handler that rewrites any of it must
/// not inherit the approval. Internal only; never
/// logged or sent over IPC.
#[derive(Clone, PartialEq)]
struct ActivationIdentity {
    tag: Option<String>,
    role: Option<SemanticRole>,
    accessible_name: String,
    href: Option<String>,
    control_type: Option<String>,
    name: Option<String>,
    value_attr: Option<String>,
    live_value: Option<String>,
    checked: Option<bool>,
    disabled: bool,
    target: Option<String>,
    formaction: Option<String>,
    formmethod: Option<String>,
    formenctype: Option<String>,
    formtarget: Option<String>,
    submit_control: bool,
    form: Option<FormIdentity>,
}

#[derive(Clone, PartialEq)]
struct FormIdentity {
    form_node: usize,
    action: Option<String>,
    method: Option<String>,
    enctype: Option<String>,
    /// Per descendant control, in document order.
    /// Password values are excluded (never submitted);
    /// their name/type/disabled still fingerprint.
    fields: Vec<FormFieldIdentity>,
    /// The exact submitted data set from the ONE
    /// shared collector (Dot #105 loop3 P2) — same
    /// entries GET submission serializes, so textarea
    /// text fallback and select absent-vs-empty are
    /// represented exactly, not approximated.
    submitted: Vec<(usize, String, String)>,
}

#[derive(Clone, PartialEq)]
struct FormFieldIdentity {
    node: usize,
    tag: String,
    control_type: Option<String>,
    name: Option<String>,
    value: String,
    checked: Option<bool>,
    disabled: bool,
}

/// Submit-handler recheck (ADR-0085): the form
/// identity about to be sent must be the identity
/// policy evaluated. Exact equality, except the
/// one intended mutation of `TypeText`+Enter: the
/// typed field's value, which must equal exactly
/// the typed value (append or clear-first result)
/// in the submitted data set — an input/change/
/// submit handler that reformats it, rewrites any
/// other field, adds a field (password included:
/// its type/name fingerprint), or retargets
/// action/method/enctype refuses the submission
/// before anything is sent.
fn form_identity_matches(
    observed: &FormIdentity,
    current: &FormIdentity,
    typed: Option<(usize, &str)>,
) -> bool {
    if observed.form_node != current.form_node
        || observed.action != current.action
        || observed.method != current.method
        || observed.enctype != current.enctype
        || observed.fields.len() != current.fields.len()
        || observed.submitted.len() != current.submitted.len()
    {
        return false;
    }
    let fields_match = observed
        .fields
        .iter()
        .zip(&current.fields)
        .all(|(obs, cur)| {
            if typed.is_some_and(|(node, _)| node == obs.node) {
                obs.node == cur.node
                    && obs.tag == cur.tag
                    && obs.control_type == cur.control_type
                    && obs.name == cur.name
                    && obs.checked == cur.checked
                    && obs.disabled == cur.disabled
            } else {
                obs == cur
            }
        });
    let submitted_match = observed
        .submitted
        .iter()
        .zip(&current.submitted)
        .all(|(obs, cur)| match typed {
            Some((node, value)) if node == obs.0 => {
                cur.0 == obs.0 && cur.1 == obs.1 && cur.2 == value
            }
            _ => obs == cur,
        });
    fields_match && submitted_match
}

/// Link-activation destination of a node (ADR-0086):
/// the whole raw `href` of the nearest ancestor-or-self
/// `<a href>` — the anchor `js_runtime`'s click dispatch
/// would navigate to, and the destination the
/// `link_destinations` sidecar names for policy. `None`
/// when no such anchor exists at capture time. The walk
/// is capped at the node count, like the dispatch chain,
/// so a corrupted parent cycle cannot loop forever.
fn link_activation_href(doc: &Document, dom_id: dom_css::DomNodeId) -> Option<String> {
    let mut cursor = Some(dom_id);
    for _ in 0..=doc.nodes.len() {
        let id = cursor?;
        if let dom_css::NodeKind::Element { tag, attrs } = &doc.get(id).kind {
            if tag == "a" {
                if let Some(href) = attrs.get("href") {
                    return Some(href.clone());
                }
            }
        }
        cursor = doc.get(id).parent;
    }
    None
}

/// Link handler-rewrite recheck (ADR-0086), the link
/// analogue of the ADR-0085 form recheck: the final
/// link destination a click dispatch reports must be
/// *exactly* the destination policy evaluated before
/// any handler ran. A handler rewriting the href —
/// same-origin included, `javascript:`/`data:`/blocked/
/// cross-origin included — or adding an href where none
/// was evaluated (`observed: None`, a focus/blur/keydown
/// handler created the activation) refuses. No reported
/// navigation (`preventDefault`, href removed) is not a
/// refusal: nothing will be fetched.
fn link_destination_matches(observed: &Option<String>, requested: Option<&str>) -> bool {
    match requested {
        None => true,
        Some(destination) => observed.as_deref() == Some(destination),
    }
}

#[derive(Clone, Copy)]
struct FocusValidation<'a> {
    is_click: bool,
    is_type: bool,
    select_option: Option<&'a str>,
    allow_password: bool,
}

struct RendererState {
    tab_id: TabId,
    net: TabNetworkClient,
    /// Latest shell-issued redirect gate (ADR-0084):
    /// updated by every navigation-capable IPC
    /// message, applied to every fetch navigate_to
    /// makes (including JS/human-triggered ones).
    navigation_gate: NavigationGate,
    doc: Document,
    layout_tree: LayoutTree,
    extractor: SemanticExtractor,
    history: SemanticHistory,
    nav_history: NavHistory,
    /// Document group of the live document (ADR-0088):
    /// the group whose entries a same-document traversal
    /// may land on without fetching. Updated on every
    /// navigation/traversal commit; a pushState entry
    /// joins the current entry's group only while it is
    /// the live group.
    live_document_group: u64,
    /// Boa behind the `JsEngine` trait: the host owns policy /
    /// taint / epoch / ref tables; the engine only gets a
    /// `&mut Document` and returns a mutation/navigation report.
    js: Box<dyn JsEngine>,
    shm: ShmFrameStore,
    viewport: Rect,
    scroll_offset: (f32, f32),
    pending_fragment_scroll: Option<String>,
    /// Scroll-container offsets by agent id (PR5), owned
    /// here because layout is recomputed per epoch: after
    /// each layout the offsets are written back onto the
    /// matching scrollable boxes (synthetic ids included).
    /// Cleared on navigation to a different document;
    /// entries whose box vanished are pruned on relayout.
    container_scroll: std::collections::HashMap<AgentNodeId, (f32, f32)>,
    epoch: DomEpoch,
    /// Layout/paint epoch (ADR-0070): advances on every
    /// commit, including scroll/resize/reflow commits that
    /// leave `epoch` untouched.
    layout_epoch: LayoutPaintEpoch,
    /// Identity of the current committed navigation
    /// (ADR-0075): starts at 1 for the seeded document,
    /// increments on every navigation commit (including
    /// same-URL reload/traversal), and binds diff bases
    /// and observations to one document generation.
    navigation_id: NavigationId,
    /// Bounded per-epoch CSS diagnostics (local telemetry,
    /// never sent over IPC).
    css_diagnostics: CssDiagnostics,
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

/// Desired start coordinate of a target of `size` inside
/// a clip/viewport span `[clip_start, clip_start +
/// clip_size)` for an explicit alignment (ADR-0083).
/// `None` for `Nearest`, whose desired start depends on
/// the target's current position (minimal movement).
fn aligned_target_start(
    alignment: ScrollAlignment,
    size: f32,
    clip_start: f32,
    clip_size: f32,
) -> Option<f32> {
    match alignment {
        ScrollAlignment::Start => Some(clip_start),
        ScrollAlignment::Center => Some(clip_start + (clip_size - size) / 2.0),
        ScrollAlignment::End => Some(clip_start + clip_size - size),
        ScrollAlignment::Nearest => None,
    }
}

/// Shift to add to the target's current start coordinate
/// to reach its aligned position. A scroll offset moves
/// by the negation: increasing the offset moves the
/// target toward smaller viewport coordinates.
/// `Nearest` is the minimal reveal: align the start edge
/// when the target starts before the clip or is at least
/// clip-sized, align the end edge when it overflows the
/// clip end, otherwise do not move.
fn aligned_shift(
    alignment: ScrollAlignment,
    start: f32,
    size: f32,
    clip_start: f32,
    clip_size: f32,
) -> f32 {
    if let Some(desired) = aligned_target_start(alignment, size, clip_start, clip_size) {
        return desired - start;
    }
    if size >= clip_size || start < clip_start {
        clip_start - start
    } else if start + size > clip_start + clip_size {
        clip_start + clip_size - (start + size)
    } else {
        0.0
    }
}

impl RendererState {
    fn save_current_scroll_state(&mut self) {
        self.nav_history
            .save_current_scroll(self.scroll_offset, &self.container_scroll);
    }

    fn new(tab_id: TabId, shm_dir: PathBuf) -> Self {
        Self::new_with_net(
            tab_id,
            shm_dir,
            TabNetworkClient::new("AiBrowser/0.1 (Rust; SandboxedRenderer)").unwrap(),
        )
    }

    /// Offline-corpus renderer (ADR-0074, Dot #90 loop 1
    /// P2-01): the network client is restricted to the
    /// one fixture origin, so JS/form/redirect navigation
    /// constructed at runtime cannot fetch off-origin even
    /// if the corpus sanitizer never saw the URL text.
    fn new_restricted(
        tab_id: TabId,
        shm_dir: PathBuf,
        allowed_origin: &str,
    ) -> Result<Self, net::NetError> {
        let net = TabNetworkClient::new_allowed_origin(
            "AiBrowser/0.1 (Rust; SandboxedRenderer)",
            allowed_origin,
        )?;
        Ok(Self::new_with_net(tab_id, shm_dir, net))
    }

    fn new_with_net(tab_id: TabId, shm_dir: PathBuf, net: TabNetworkClient) -> Self {
        let viewport = Rect {
            x: 0.0,
            y: 0.0,
            width: 920.0,
            height: 760.0,
        };
        let doc = Document::parse_simple_html(
            "about:blank",
            "<html><head><title>New Tab</title></head><body><h1>AI-Native Browser</h1></body></html>",
        );
        let mut css_diagnostics = CssDiagnostics::new(DomEpoch(1));
        let mut layout_tree = SemanticExtractor::layout_document_with_diagnostics(
            &doc,
            viewport,
            DomEpoch(1),
            &mut css_diagnostics,
        );
        layout_tree.layout_epoch = LayoutPaintEpoch(1);
        let extractor = SemanticExtractor::new(TaintFilterConfig::default());
        let mut history = SemanticHistory::new(32);
        let initial_snap = extractor.extract(
            &layout_tree,
            DomEpoch(1),
            doc.url.clone(),
            &doc.title,
            viewport,
            (0.0, 0.0),
            ExtractOptions {
                viewport_only: false,
                max_nodes: 512,
            },
        );
        history.commit_observed(
            initial_snap,
            LayoutPaintEpoch(1),
            NavigationId(1),
            Vec::new(),
        );

        let mut state = Self {
            tab_id,
            net,
            navigation_gate: NavigationGate::same_origin_only(),
            doc,
            layout_tree,
            extractor,
            history,
            nav_history: NavHistory::new(),
            live_document_group: 0,
            js: Box::new(JsRuntime::new(100_000)),
            shm: ShmFrameStore::new(shm_dir).expect("failed to init shm frame store"),
            viewport,
            scroll_offset: (0.0, 0.0),
            pending_fragment_scroll: None,
            container_scroll: std::collections::HashMap::new(),
            epoch: DomEpoch(1),
            layout_epoch: LayoutPaintEpoch(1),
            navigation_id: NavigationId(1),
            css_diagnostics,
        };
        state.sync_js_history();
        state
    }

    #[cfg(test)]
    fn epochs(&self) -> SnapshotEpochs {
        SnapshotEpochs {
            dom: self.epoch,
            layout: self.layout_epoch,
        }
    }

    /// Readonly input/textarea agent ids in document
    /// order (ADR-0073), from the current layout tree.
    fn readonly_node_ids(&self) -> Vec<AgentNodeId> {
        let mut boxes: Vec<_> = self
            .layout_tree
            .boxes
            .iter()
            .filter(|b| b.readonly)
            .filter_map(|b| b.agent_id.map(|id| (b.doc_order, id)))
            .collect();
        boxes.sort_by_key(|(doc_order, _)| *doc_order);
        boxes.into_iter().map(|(_, id)| id).collect()
    }

    /// Form destinations by submitting node
    /// (ADR-0082/0085), in document order: the
    /// policy-only sidecar
    /// `ObservedSnapshot::form_actions`. The
    /// destination rides WHOLE (Dot #107 loop1 P2)
    /// — policy must measure the full encoded GET
    /// query, never a 512-char prefix; POST carries
    /// the bare action plus its body length in
    /// `form_post_bodies`.
    fn form_actions(&self) -> Vec<(AgentNodeId, TaintedText)> {
        let mut boxes: Vec<_> = self
            .layout_tree
            .boxes
            .iter()
            .filter_map(|b| {
                let action = b.raw_form_action.as_deref()?;
                if action.trim().is_empty() {
                    return None;
                }
                b.agent_id.map(|id| {
                    (
                        b.doc_order,
                        id,
                        TaintedText::from_untrusted(action.to_string()),
                    )
                })
            })
            .collect();
        boxes.sort_by_key(|(doc_order, _, _)| *doc_order);
        boxes
            .into_iter()
            .map(|(_, id, action)| (id, action))
            .collect()
    }

    /// Encoded POST body lengths by submitting node
    /// (ADR-0085), in document order: the policy-only
    /// sidecar `ObservedSnapshot::form_post_bodies`.
    /// Length only — field values stay in the
    /// renderer.
    fn form_post_bodies(&self) -> Vec<(AgentNodeId, usize)> {
        let mut boxes: Vec<_> = self
            .layout_tree
            .boxes
            .iter()
            .filter_map(|b| {
                let body_len = b.raw_form_post_body_len?;
                b.agent_id.map(|id| (b.doc_order, id, body_len))
            })
            .collect();
        boxes.sort_by_key(|(doc_order, _, _)| *doc_order);
        boxes
            .into_iter()
            .map(|(_, id, body_len)| (id, body_len))
            .collect()
    }

    /// Encoded lengths of submitting nodes' own
    /// submitted values (Dot #114 loop1 P2), in
    /// document order: the policy-only sidecar
    /// `ObservedSnapshot::form_post_field_lens`.
    /// Length only — field values stay in the
    /// renderer.
    fn form_post_field_lens(&self) -> Vec<(AgentNodeId, usize)> {
        let mut boxes: Vec<_> = self
            .layout_tree
            .boxes
            .iter()
            .filter_map(|b| {
                let field_len = b.raw_form_post_field_len?;
                b.agent_id.map(|id| (b.doc_order, id, field_len))
            })
            .collect();
        boxes.sort_by_key(|(doc_order, _, _)| *doc_order);
        boxes
            .into_iter()
            .map(|(_, id, field_len)| (id, field_len))
            .collect()
    }

    /// Full link destinations by node (Dot #107 loop1
    /// P2), in document order: the policy-only sidecar
    /// `ObservedSnapshot::link_destinations`. The
    /// snapshot `href` stays 512-char-truncated for
    /// the model; policy gates the whole attribute
    /// the renderer would actually navigate to. The
    /// destination is the node's link-*activation*
    /// href (ADR-0086): the nearest ancestor-or-self
    /// `<a href>`, so a clickable descendant inside a
    /// link (button, checkbox, text field) names the
    /// destination its click would navigate to, not
    /// only the anchor node itself.
    fn link_destinations(&self) -> Vec<(AgentNodeId, TaintedText)> {
        let mut boxes: Vec<_> = self
            .layout_tree
            .boxes
            .iter()
            .filter_map(|b| {
                let agent_id = b.agent_id?;
                let dom_id = self.doc.lookup_agent_node(agent_id)?;
                let href = link_activation_href(&self.doc, dom_id)?;
                if href.trim().is_empty() {
                    return None;
                }
                Some((b.doc_order, agent_id, TaintedText::from_untrusted(href)))
            })
            .collect();
        boxes.sort_by_key(|(doc_order, _, _)| *doc_order);
        boxes.into_iter().map(|(_, id, href)| (id, href)).collect()
    }

    /// Sync the JS history/location mirror from the
    /// authoritative entry + live document URL (ADR-0088).
    fn sync_js_history(&mut self) {
        let state = self.nav_history.current_entry().state_for(&self.doc.url);
        let length = self.nav_history.len();
        let cursor = self.nav_history.cursor();
        let url = self.doc.url.clone();
        self.js
            .set_history_snapshot(&url, state.as_deref(), length, cursor);
    }

    /// Drain and commit queued push/replace/fragment
    /// requests (ADR-0088/0091), re-validating each
    /// against the live document URL — same-origin,
    /// http/https, no userinfo, URL/state caps, and for
    /// fragment requests the fragment-only shape —
    /// exactly as the JS layer did (defense in depth: a
    /// compromised or buggy JS layer still cannot mint a
    /// cross-origin entry). Requests apply in call
    /// order; the first refusal drops it and everything
    /// queued behind it and resyncs the JS mirror to the
    /// last committed entry, so page-visible state never
    /// claims an entry the host refused. A committed
    /// fragment entry preserves the current entry's
    /// state + state_origin and dispatches `hashchange`
    /// (old/new URL pair) after the batch commits;
    /// push/replaceState never dispatch it. A handler
    /// that sets the hash again queues the next round:
    /// at most 4 settle rounds run, excess requests are
    /// dropped and the mirror resyncs, so a hashchange
    /// ping-pong cannot loop the renderer. No fetch, no
    /// NavigationId change: the document is the same,
    /// only its URL identity moved — the caller's commit
    /// advances DomEpoch once for the whole settle.
    fn apply_pending_history(&mut self) {
        for _round in 0..4 {
            let requests = self.js.take_history_requests();
            if requests.is_empty() {
                break;
            }
            let mut hash_events: Vec<(String, String)> = Vec::new();
            for request in requests {
                let valid = request.url.len() <= js_runtime::MAX_HISTORY_URL_BYTES
                    && request
                        .state
                        .as_ref()
                        .is_none_or(|state| state.len() <= js_runtime::MAX_HISTORY_STATE_BYTES)
                    && self.live_document_group == self.nav_history.current_entry().document_group
                    && same_origin_http_url(&self.doc.url, &request.url)
                    && (!request.fragment || fragment_only(&self.doc.url, &request.url));
                if !valid {
                    break;
                }
                self.save_current_scroll_state();
                if request.fragment {
                    // Preserve state + owner origin exactly:
                    // a fragment entry is the same document
                    // state at a new fragment (ADR-0091).
                    let entry = self.nav_history.current_entry();
                    let state = entry.state.clone();
                    let state_origin = entry.state_origin.clone();
                    let old_url = self.doc.url.clone();
                    self.nav_history.push_same_document(
                        request.url.clone(),
                        state,
                        state_origin,
                        self.scroll_offset,
                    );
                    self.doc.url = request.url.clone();
                    self.pending_fragment_scroll = fragment_of(&request.url);
                    hash_events.push((old_url, request.url));
                } else if request.replace {
                    self.nav_history.replace_current(
                        request.url.clone(),
                        request.state,
                        origin_of(&self.doc.url),
                    );
                    self.doc.url = request.url;
                } else {
                    self.nav_history.push_same_document(
                        request.url.clone(),
                        request.state,
                        origin_of(&self.doc.url),
                        self.scroll_offset,
                    );
                    self.doc.url = request.url;
                }
            }
            self.sync_js_history();
            if hash_events.is_empty() {
                break;
            }
            for (old_url, new_url) in &hash_events {
                let _report = self.js.dispatch_hashchange(&mut self.doc, old_url, new_url);
            }
        }
        // Settle excess (or a refusal's tail): dropped,
        // mirror resynced to the last committed entry.
        if !self.js.take_history_requests().is_empty() {
            self.sync_js_history();
        }
    }

    /// Whether traversing to `entry` is same-document
    /// (ADR-0088): same document group as the current
    /// entry, that group is the live document, and the
    /// target URL is same-origin http/https without
    /// userinfo against the live document URL. The origin
    /// check is what stops a redirect landing (entry URL
    /// pre-redirect, document URL cross-origin) from
    /// turning a sibling entry into an ungated
    /// cross-origin URL swap. Anything else re-fetches
    /// through the gated path.
    fn entry_is_same_document(&self, entry: &NavEntry) -> bool {
        entry.document_group == self.nav_history.current_entry().document_group
            && entry.document_group == self.live_document_group
            && same_origin_http_url(&self.doc.url, &entry.url)
    }

    /// Relayout after a DOM mutation: both epochs advance.
    fn relayout_and_commit(&mut self) -> (DomEpoch, bool) {
        // Commit any push/replace the handlers queued
        // before the epoch advances (ADR-0088): the URL
        // identity change and the DOM mutation land in
        // the same epoch, and error paths that commit via
        // here never lose a queued entry.
        self.apply_pending_history();
        let (epoch, _, interactive) = self.commit_layout(true);
        (epoch, interactive)
    }

    /// Commit one layout/paint state (ADR-0070). The
    /// layout epoch always advances — scroll, resize, and
    /// reflow all move geometry — while the DOM epoch
    /// advances only when `dom_changed`. A scroll-only
    /// commit therefore invalidates action snapshots taken
    /// before it without pretending the DOM mutated.
    fn commit_layout(&mut self, dom_changed: bool) -> (DomEpoch, LayoutPaintEpoch, bool) {
        if dom_changed {
            self.epoch = DomEpoch(self.epoch.0 + 1);
        }
        self.layout_epoch = LayoutPaintEpoch(self.layout_epoch.0 + 1);
        self.layout_tree = SemanticExtractor::layout_document_with_diagnostics(
            &self.doc,
            self.viewport,
            self.epoch,
            &mut self.css_diagnostics,
        );
        // Re-apply scroll-container offsets to the fresh
        // layout and prune entries whose container is gone
        // or no longer scrollable (PR5).
        let live: std::collections::HashSet<AgentNodeId> = self
            .layout_tree
            .boxes
            .iter()
            .filter(|b| b.is_scroll_container())
            .filter_map(|b| b.agent_id)
            .collect();
        self.container_scroll.retain(|id, _| live.contains(id));
        self.layout_tree.layout_epoch = self.layout_epoch;
        self.layout_tree
            .apply_container_scroll(&self.container_scroll);
        // Persist the clamped offsets (Dot #89 loop 2
        // P3): paint clamps a stale offset from a taller
        // layout, but the stored map must not keep the
        // out-of-range value, or a later relayout that
        // grows the content again would resurrect a
        // scroll position the user never chose.
        let clamped: Vec<(AgentNodeId, (f32, f32))> = self
            .layout_tree
            .boxes
            .iter()
            .filter(|b| b.is_scroll_container())
            .filter_map(|b| {
                b.agent_id
                    .filter(|id| self.container_scroll.contains_key(id))
                    .map(|id| (id, b.clamped_scroll_offset()))
            })
            .collect();
        for (id, offset) in clamped {
            self.container_scroll.insert(id, offset);
            if let Some(b) = self
                .layout_tree
                .boxes
                .iter_mut()
                .find(|b| b.agent_id == Some(id) && b.is_scroll_container())
            {
                b.scroll_offset = offset;
            }
        }
        // Scroll preservation with clamping (ADR-0073):
        // container offsets are re-applied above (paint
        // clamps each to its extent), and the document
        // offset — preserved across the relayout — clamps
        // to the new content extent, so a mutation that
        // shrinks the page cannot leave the viewport
        // scrolled past the end. Fixed/top-layer boxes
        // live in viewport space and do not extend the
        // document.
        let (mut extent_x, mut extent_y) = (0.0f32, 0.0f32);
        for b in &self.layout_tree.boxes {
            if b.in_fixed_subtree || b.id == self.layout_tree.root {
                continue;
            }
            let right = b.border_box.x + b.border_box.width;
            let bottom = b.border_box.y + b.border_box.height;
            if right.is_finite() {
                extent_x = extent_x.max(right);
            }
            if bottom.is_finite() {
                extent_y = extent_y.max(bottom);
            }
        }
        let max_x = (extent_x - self.viewport.width).max(0.0);
        let max_y = (extent_y - self.viewport.height).max(0.0);
        let clamp_scroll = |(x, y): (f32, f32)| (x.clamp(0.0, max_x), y.clamp(0.0, max_y));
        self.scroll_offset = clamp_scroll(self.scroll_offset);
        if let Some(raw) = self.pending_fragment_scroll.take() {
            self.scroll_to_fragment(&raw);
            // Start alignment may put the viewport beyond the end when
            // the target is near the trailing edge of the document.
            self.scroll_offset = clamp_scroll(self.scroll_offset);
            self.save_current_scroll_state();
        }
        let snap = self.extractor.extract(
            &self.layout_tree,
            self.epoch,
            self.doc.url.clone(),
            &self.doc.title,
            self.viewport,
            self.scroll_offset,
            ExtractOptions {
                viewport_only: false,
                max_nodes: 512,
            },
        );
        let readonly_nodes = self.readonly_node_ids();
        let report = self.history.commit_observed(
            snap,
            self.layout_epoch,
            self.navigation_id,
            readonly_nodes,
        );
        (
            report.epoch,
            self.layout_epoch,
            report.interactive_nodes_changed,
        )
    }

    /// Reusable navigation flow shared by `ShellToRenderer::Navigate`
    /// and link-click navigation: fetch -> parse -> reset JS state ->
    /// eval inline scripts -> relayout -> NavigationCommitted +
    /// FramePresented. `response_id` is `Some(req_id)` for a direct
    /// Navigate RPC (NavigationCommitted is the RPC response) and
    /// `None` when navigation is a push triggered by a click (the RPC
    /// response is the ActionResult sent by the caller). Returns the
    /// new epoch, or `None` when the fetch failed (document unchanged).
    /// `mode` records the destination in the session history only for
    /// `HistoryMode::Push`; `Traverse` replays an existing entry
    /// (GoBack / GoForward / Reload) without touching the stack.
    async fn navigate_to(
        &mut self,
        stream: &mut TcpStream,
        url: &str,
        post_body: Option<String>,
        response_id: Option<RequestId>,
        mode: HistoryMode,
    ) -> Option<DomEpoch> {
        let gate = self.navigation_gate.clone();
        let resp = match post_body {
            Some(body) => self.net.post_document_gated(url, body, &gate).await,
            None => self.net.fetch_document_gated(url, &gate).await,
        }
        .ok()?;
        // A successful fetch replaces the document. On failure any
        // pending fragment still belongs to the document that stayed live.
        self.pending_fragment_scroll = None;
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
        // Save the leaving page's scroll on its history entry,
        // then start the new document at the top (Push) or at
        // the entry's saved offset (Traverse) — never inherit
        // the previous page's offset by accident (bug #54).
        self.save_current_scroll_state();
        // Scroll-container offsets belong to the leaving
        // document; only a reload of the same URL keeps
        // them (agent ids are reallocated identically for
        // identical markup, and relayout prunes the rest).
        let same_document = self.doc.url == resp.final_url;
        self.doc = Document::parse_simple_html(resp.final_url.clone(), &resp.body);
        // New document generation (ADR-0075), even for a
        // same-URL reload: prior diff bases/observations
        // are invalid from this commit on.
        self.navigation_id = NavigationId(self.navigation_id.0 + 1);
        let landed_state = match mode {
            HistoryMode::Push => {
                self.pending_fragment_scroll = fragment_of(&resp.final_url);
                self.nav_history.push(resp.final_url.clone());
                self.scroll_offset = (0.0, 0.0);
                self.container_scroll.clear();
                None
            }
            HistoryMode::Traverse {
                restore_scroll,
                state,
                state_origin,
                target_cursor,
            } => {
                self.scroll_offset = restore_scroll;
                if !same_document {
                    self.container_scroll.clear();
                }
                // Fetch succeeded: the cursor lands now,
                // before inline scripts, so a script
                // pushState truncates the forward branch
                // of the landed entry (ADR-0088).
                self.nav_history.cursor =
                    target_cursor.min(self.nav_history.len().saturating_sub(1));
                // Owner-origin isolation (Dot #120 loop1
                // P1): a redirect landing cross-origin
                // reads null and the entry's stored state
                // is cleared, never handed to the new
                // origin's scripts.
                let landed = match (&state, &state_origin) {
                    (Some(state), Some(owner))
                        if origin_of(&resp.final_url).as_deref() == Some(owner) =>
                    {
                        Some(state.clone())
                    }
                    _ => None,
                };
                if landed.is_none() {
                    let cursor = self.nav_history.cursor;
                    self.nav_history.entries[cursor].clear_state_unless_owner(&resp.final_url);
                }
                landed
            }
        };
        self.live_document_group = self.nav_history.current_entry().document_group;
        // A fetch rebuilds node identities, even when it lands in an old
        // history group. Do not let a later same-document traversal apply
        // container offsets from the previous instance of that group.
        for entry in &mut self.nav_history.entries {
            if entry.document_group == self.live_document_group {
                entry.container_scroll.clear();
            }
        }
        // Fresh document, fresh JS state: no globals from the
        // previous page may leak across this navigation.
        self.js.reset_for_navigation();
        // Sync location/history before inline scripts: a
        // landing script reads the landed URL, state, and
        // length, and may push/replace from there.
        self.js.set_history_snapshot(
            &resp.final_url,
            landed_state.as_deref(),
            self.nav_history.len(),
            self.nav_history.cursor(),
        );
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
        let envelope = IpcEnvelope {
            tab_id: self.tab_id,
            request_id: response_id,
            payload: RendererToShell::NavigationCommitted {
                // The live document URL: an inline
                // script may have pushState'd during
                // load (ADR-0088), and the committed
                // identity is where the document
                // actually sits.
                url: self.doc.url.clone(),
                title: TaintedText::from_untrusted(self.doc.title.clone()),
                epoch: new_epoch,
                layout_epoch: self.layout_epoch,
                navigation_id: self.navigation_id,
            },
        };
        let _ = self.write_reply(stream, envelope).await;
        self.push_frame_presented(stream).await;
        Some(new_epoch)
    }

    /// Honour a page-requested navigation (link or
    /// form submission, ADR-0085): resolve against
    /// the document URL, http/https only, and a POST
    /// action carrying userinfo refuses outright —
    /// page-authored credentials must never ride a
    /// state-changing request (policy hard-denies
    /// the same shape before IPC; this is the
    /// renderer backstop for human submission too).
    /// Push history on success; `None` leaves the
    /// document/history/epoch untouched.
    async fn navigate_request(
        &mut self,
        stream: &mut TcpStream,
        request: NavigationRequest,
    ) -> Option<DomEpoch> {
        self.navigate_request_with_reply(stream, request, None)
            .await
    }

    async fn navigate_request_with_reply(
        &mut self,
        stream: &mut TcpStream,
        request: NavigationRequest,
        response_id: Option<RequestId>,
    ) -> Option<DomEpoch> {
        let (raw, post_body, is_form) = match request {
            NavigationRequest::Get(href) => (href, None, false),
            NavigationRequest::FormGet(href) => (href, None, true),
            NavigationRequest::Post { action, body } => (action, Some(body), true),
        };
        // Resolve against the pre-push document URL
        // (ADR-0088): a handler pushState must not
        // retarget a relative destination policy
        // evaluated against the observed base, even
        // same-origin. The queued push still lands
        // before the navigation entry below, so history
        // order matches the page's actions; only the
        // destination binding is pinned.
        let url = resolve_href(&self.doc.url, &raw)?;
        if post_body.is_some() {
            let parsed = url::Url::parse(&url).ok()?;
            if !parsed.username().is_empty() || parsed.password().is_some() {
                return None;
            }
        }
        self.apply_pending_history();
        // Fragment-only link click (ADR-0091): commit a
        // same-document entry preserving state +
        // state_origin and dispatch `hashchange` — no
        // fetch, NavigationId unchanged, one DomEpoch
        // advance for click + entry + handlers. A form
        // submission never takes this path. An exact
        // same-URL anchor is a no-entry commit; an
        // over-cap fragment URL commits the click only
        // (no entry, no event, no fetch of a URL the
        // history caps refuse to record). Valid anchors
        // scroll even when re-clicking the same URL (ADR-0092).
        if post_body.is_none() && !is_form && fragment_only(&self.doc.url, &url) {
            if url.len() <= js_runtime::MAX_HISTORY_URL_BYTES {
                self.pending_fragment_scroll = fragment_of(&url);
            }
            if url != self.doc.url && url.len() <= js_runtime::MAX_HISTORY_URL_BYTES {
                self.save_current_scroll_state();
                let entry = self.nav_history.current_entry();
                let state = entry.state.clone();
                let state_origin = entry.state_origin.clone();
                let old_url = self.doc.url.clone();
                self.nav_history.push_same_document(
                    url.clone(),
                    state,
                    state_origin,
                    self.scroll_offset,
                );
                self.doc.url = url.clone();
                self.sync_js_history();
                let _report = self.js.dispatch_hashchange(&mut self.doc, &old_url, &url);
            }
            let (new_epoch, _) = self.relayout_and_commit();
            self.push_epoch_advanced(stream).await;
            self.push_frame_presented(stream).await;
            if let Some(response_id) = response_id {
                let _ = self
                    .write_reply(
                        stream,
                        IpcEnvelope {
                            tab_id: self.tab_id,
                            request_id: Some(response_id),
                            payload: RendererToShell::NavigationCommitted {
                                url: self.doc.url.clone(),
                                title: TaintedText::from_untrusted(self.doc.title.clone()),
                                epoch: new_epoch,
                                layout_epoch: self.layout_epoch,
                                navigation_id: self.navigation_id,
                            },
                        },
                    )
                    .await;
            }
            return Some(new_epoch);
        }
        self.navigate_to(stream, &url, post_body, response_id, HistoryMode::Push)
            .await
    }

    /// Restores the seeded `about:blank` document locally: it cannot
    /// be fetched, so a Back/Forward onto it is a local navigation,
    /// not an HTTP one. Rebuilds the exact seeded blank document,
    /// resets the JS context, and commits a new epoch — the post-fetch
    /// half of `navigate_to`, shared so the blank page a Back lands on
    /// is identical to the tab's initial page. Returns the new epoch.
    /// (Review 1/3 on PR #4: about:blank handled explicitly — the
    /// old code moved the history cursor while the previous page
    /// stayed displayed, the Task 14 deferred edge.)
    async fn restore_about_blank(
        &mut self,
        stream: &mut TcpStream,
        response_id: Option<RequestId>,
        restore_scroll: (f32, f32),
    ) -> DomEpoch {
        self.save_current_scroll_state();
        self.scroll_offset = restore_scroll;
        self.container_scroll.clear();
        self.navigation_id = NavigationId(self.navigation_id.0 + 1);
        self.doc = Document::parse_simple_html(
            "about:blank",
            "<html><head><title>New Tab</title></head><body><h1>AI-Native Browser</h1></body></html>",
        );
        // Fresh document, fresh JS state, same as navigate_to.
        self.js.reset_for_navigation();
        self.live_document_group = 0;
        self.js.set_history_snapshot(
            "about:blank",
            None,
            self.nav_history.len(),
            self.nav_history.cursor(),
        );
        let (new_epoch, _) = self.relayout_and_commit();
        let envelope = IpcEnvelope {
            tab_id: self.tab_id,
            request_id: response_id,
            payload: RendererToShell::NavigationCommitted {
                url: "about:blank".to_string(),
                title: TaintedText::from_untrusted(self.doc.title.clone()),
                epoch: new_epoch,
                layout_epoch: self.layout_epoch,
                navigation_id: self.navigation_id,
            },
        };
        let _ = self.write_reply(stream, envelope).await;
        self.push_frame_presented(stream).await;
        new_epoch
    }

    /// Best-effort FramePresented push for the current layout epoch.
    async fn push_frame_presented(&self, stream: &mut TcpStream) {
        if let Some(frame) = self.rasterize_to_shm() {
            let _ = write_frame(
                stream,
                &IpcEnvelope {
                    tab_id: self.tab_id,
                    request_id: None,
                    payload: RendererToShell::FramePresented {
                        frame,
                        epoch: self.epoch,
                        layout_epoch: self.layout_epoch,
                    },
                },
            )
            .await;
        }
    }

    /// Best-effort DomEpochAdvanced push (unsolicited, e.g. after a
    /// human pointer click mutates the DOM).
    async fn push_epoch_advanced(&self, stream: &mut TcpStream) {
        let _ = write_frame(
            stream,
            &IpcEnvelope {
                tab_id: self.tab_id,
                request_id: None,
                payload: RendererToShell::DomEpochAdvanced {
                    new_epoch: self.epoch,
                    layout_epoch: self.layout_epoch,
                    interactive_nodes_changed: true,
                },
            },
        )
        .await;
    }

    /// Best-effort layout/paint epoch push after a
    /// scroll/resize/reflow commit with no DOM mutation,
    /// so the bridge's live epoch pair stays current and
    /// stale action snapshots deny in policy (ADR-0070).
    async fn push_layout_epoch_advanced(&self, stream: &mut TcpStream) {
        let _ = write_frame(
            stream,
            &IpcEnvelope {
                tab_id: self.tab_id,
                request_id: None,
                payload: RendererToShell::LayoutPaintEpochAdvanced {
                    epoch: self.epoch,
                    new_layout_epoch: self.layout_epoch,
                },
            },
        )
        .await;
    }

    /// No-hang reply for a navigation-history RPC that cannot move:
    /// GoBack at index 0, GoForward at the end of history, Reload on
    /// a non-HTTP URL, or a GoBack/GoForward target that is not
    /// http/https. Answers with the *current* document so the RPC
    /// caller (which awaits `NavigationCommitted`) never hangs. Only
    /// sends when `response_id` is `Some` — an unsolicited history
    /// message has no waiter to resolve.
    /// Dot #107 loop2 P1: a history traversal / reload
    /// whose fetch failed answers `NavigationFailed`
    /// under the same request id — never a committed
    /// reply carrying the old document, which the shell
    /// read as success. Document and history cursor are
    /// untouched (navigate_to commits only after a
    /// successful fetch; the cursor moves only after
    /// that), so a retry traverses the same target.
    /// Bounds, about:blank, and TOCTOU mismatches are
    /// no-ops and keep the committed reply below.
    /// Emit a queued page request (ADR-0091/0094), bound to the current
    /// navigation + epoch pair. Ordering contract
    /// (Dot #129 P2): this push must reach the wire
    /// BEFORE the RPC reply for the message that queued
    /// it. The shell reader enqueues pushes and resolves
    /// replies in wire order, so push-before-reply
    /// guarantees the request is in the owner's queue
    /// when the owner wakes on the reply and pumps —
    /// reply-first let the pump observe `None` and the
    /// request go stale on the next action.
    async fn flush_pending_page_request<W: AsyncWrite + Unpin>(&mut self, stream: &mut W) {
        let payload = match self.js.take_pending_page_request() {
            Some(PendingPageRequest::Traversal(direction)) => {
                RendererToShell::PageHistoryTraversalRequested {
                    direction,
                    navigation_id: self.navigation_id,
                    epoch: self.epoch,
                    layout_epoch: self.layout_epoch,
                }
            }
            Some(PendingPageRequest::Navigation(request)) => {
                RendererToShell::PageNavigationRequested {
                    url: request.url,
                    kind: request.kind,
                    navigation_id: self.navigation_id,
                    epoch: self.epoch,
                    layout_epoch: self.layout_epoch,
                }
            }
            None => return,
        };
        let _ = write_frame(
            stream,
            &IpcEnvelope {
                tab_id: self.tab_id,
                request_id: None,
                payload,
            },
        )
        .await;
    }

    /// Write an RPC reply, flushing any queued
    /// page request push first (see
    /// `flush_pending_page_request`). Every reply site
    /// goes through here so the ordering contract
    /// cannot be bypassed by a new arm.
    async fn write_reply<W: AsyncWrite + Unpin>(
        &mut self,
        stream: &mut W,
        envelope: IpcEnvelope<RendererToShell>,
    ) -> Result<(), ipc_proto::framing::FramingError> {
        self.flush_pending_page_request(stream).await;
        write_frame(stream, &envelope).await
    }

    async fn send_navigation_failed_reply(
        &mut self,
        stream: &mut TcpStream,
        response_id: Option<RequestId>,
    ) {
        if let Some(req_id) = response_id {
            let _ = self
                .write_reply(
                    stream,
                    IpcEnvelope {
                        tab_id: self.tab_id,
                        request_id: Some(req_id),
                        payload: RendererToShell::NavigationFailed,
                    },
                )
                .await;
        }
    }

    async fn send_navigation_committed_reply(
        &mut self,
        stream: &mut TcpStream,
        response_id: Option<RequestId>,
    ) {
        if let Some(req_id) = response_id {
            let envelope = IpcEnvelope {
                tab_id: self.tab_id,
                request_id: Some(req_id),
                payload: RendererToShell::NavigationCommitted {
                    url: self.doc.url.clone(),
                    title: TaintedText::from_untrusted(self.doc.title.clone()),
                    epoch: self.epoch,
                    layout_epoch: self.layout_epoch,
                    navigation_id: self.navigation_id,
                },
            };
            let _ = self.write_reply(stream, envelope).await;
        }
    }

    /// Paint-order software rasterizer emitting a real RGBA frame into
    /// shared memory: white clear, then each visible box back-to-front
    /// with its effective background colour (see `raster::rasterize_layout`).
    /// Deterministic headless capture (PR #73): relayout at
    /// the requested viewport (without mutating session
    /// viewport/epoch), build the taint-gated display list,
    /// rasterize with the CPU backend, encode metadata-free
    /// PNG. Stale epoch and out-of-cap viewports are
    /// rejected, never silently captured.
    ///
    /// ADR-0072: tainted regions are redacted with an
    /// opaque fill as the last display ops, and the reply
    /// carries frame provenance (epoch pair, origin set,
    /// taint flags, redacted regions) computed from the
    /// same layout tree. Over-cap provenance refuses the
    /// capture whole.
    fn capture_frame_png(
        &self,
        expected: SnapshotEpochs,
        viewport_width: u32,
        viewport_height: u32,
        scale: f32,
    ) -> Result<ProvenancedCapture, CaptureError> {
        if expected.dom != self.epoch {
            return Err(CaptureError::StaleEpoch {
                expected: expected.dom,
                actual: self.epoch,
            });
        }
        if expected.layout != self.layout_epoch {
            return Err(CaptureError::StaleLayoutEpoch {
                expected: expected.layout,
                actual: self.layout_epoch,
            });
        }
        let viewport = Rect {
            x: 0.0,
            y: 0.0,
            width: viewport_width as f32,
            height: viewport_height as f32,
        };
        let mut diag = CssDiagnostics::new(self.epoch);
        let mut tree = SemanticExtractor::layout_document_with_diagnostics(
            &self.doc, viewport, self.epoch, &mut diag,
        );
        // The capture must show the same scroll state the
        // snapshot claims (PR5).
        tree.apply_container_scroll(&self.container_scroll);
        tree.layout_epoch = self.layout_epoch;
        let (list, taint_regions) = layout::display_list::build_display_list_with_redaction(
            &tree,
            viewport,
            self.scroll_offset,
        );
        // Provenance caps fail closed before rasterizing:
        // never a truncated origin set or a partially
        // redacted frame. The renderer loads no
        // subresources, so the origin set is exactly the
        // document origin today; a future loader extends
        // the set (and the cross-origin flag) here.
        let primary_origin = FrameOrigin::of_url(&self.doc.url);
        let origin_set = OriginSet::canonical(vec![primary_origin.clone()]);
        if origin_set.origins.len() > MAX_FRAME_ORIGINS
            || taint_regions.regions.len() > MAX_REDACTED_REGIONS
        {
            return Err(CaptureError::ProvenanceCapExceeded {
                origins: origin_set.origins.len(),
                regions: taint_regions.regions.len(),
            });
        }
        let provenance = FrameProvenance {
            dom_epoch: self.epoch,
            layout_paint_epoch: self.layout_epoch,
            primary_origin,
            origin_set,
            taint_flags: taint_regions.flags,
            redacted_regions: taint_regions.regions,
            viewport_width,
            viewport_height,
        };
        let mut backend = compositor::raster::CpuRasterBackend::new()
            .map_err(|err| CaptureError::RasterFailed(err.to_string()))?;
        let frame = compositor::raster::RasterBackend::rasterize(
            &mut backend,
            &list,
            compositor::raster::RasterTarget {
                width: viewport_width,
                height: viewport_height,
                scale,
            },
        )
        .map_err(|err| match err {
            compositor::raster::RasterError::TargetOutOfBounds(w, h, _) => {
                CaptureError::ViewportOutOfBounds {
                    width: w,
                    height: h,
                }
            }
            other => CaptureError::RasterFailed(other.to_string()),
        })?;
        let png = compositor::raster::encode_png(&frame)
            .map_err(|err| CaptureError::RasterFailed(err.to_string()))?;
        Ok(ProvenancedCapture {
            capture: CapturedFramePng {
                sha256: compositor::raster::sha256_hex(&png),
                png,
                width: frame.width,
                height: frame.height,
                epoch: self.epoch,
            },
            provenance,
        })
    }

    fn rasterize_to_shm(&self) -> Option<ipc_proto::types::ShmFrameDescriptor> {
        let (w, h, rgba) =
            raster::rasterize_layout(&self.layout_tree, self.viewport, self.scroll_offset);
        let key = format!("tab_{}_epoch_{}", self.tab_id.0, self.epoch.0);
        self.shm.write_rgba_frame(&key, w, h, &rgba).ok()
    }

    /// Human Take Over wheel (PR5): scroll chaining from
    /// the innermost scroll container under the pointer
    /// outward. Consumption is per axis: a container takes
    /// only the part of each delta it can still move (a
    /// horizontal-only scroller takes no vertical delta; a
    /// scroller reaching its edge mid-event takes only up
    /// to the edge), and the unconsumed remainder of each
    /// axis carries to the next eligible ancestor, then to
    /// the document. Treating any movement by the first
    /// container as consumption of both deltas dropped the
    /// rest of a diagonal trackpad scroll (PR #84 review).
    /// The caller relayouts and presents the new frame.
    fn apply_human_scroll(&mut self, x: f32, y: f32, delta_x: f32, delta_y: f32) {
        // A non-finite delta must not poison any offset.
        let mut remaining = (
            if delta_x.is_finite() { delta_x } else { 0.0 },
            if delta_y.is_finite() { delta_y } else { 0.0 },
        );
        let paint_list = build_paint_list(&self.layout_tree, self.viewport, self.scroll_offset);
        if let Some(hit) = hit_test_topmost(&paint_list, x, y) {
            let mut cursor = Some(hit.box_id);
            while let Some(box_id) = cursor {
                if remaining == (0.0, 0.0) {
                    break;
                }
                let b = self.layout_tree.get(box_id);
                if b.is_scroll_container() {
                    if let Some(agent_id) = b.agent_id {
                        let current = b.clamped_scroll_offset();
                        let max = b.max_scroll_offset;
                        // One axis: move as far toward the
                        // remaining delta as the clamp allows
                        // and hand back what is left over. A
                        // non-scrollable axis, or a poisoned
                        // max, consumes nothing.
                        let consume = |offset: f32, delta: f32, max: f32, scrollable: bool| {
                            if !scrollable || delta == 0.0 {
                                (offset, delta)
                            } else {
                                let bound = if max.is_finite() { max.max(0.0) } else { 0.0 };
                                let next = (offset + delta).clamp(0.0, bound);
                                (next, delta - (next - offset))
                            }
                        };
                        let (next_x, rest_x) =
                            consume(current.0, remaining.0, max.0, b.overflow[0].is_scrollable());
                        let (next_y, rest_y) =
                            consume(current.1, remaining.1, max.1, b.overflow[1].is_scrollable());
                        if (next_x, next_y) != current {
                            self.container_scroll.insert(agent_id, (next_x, next_y));
                        }
                        remaining = (rest_x, rest_y);
                    }
                }
                cursor = b.parent;
            }
        }
        // Whatever no container could take scrolls the
        // document (clamped at the origin, as ScrollBy).
        self.scroll_offset.0 = (self.scroll_offset.0 + remaining.0).max(0.0);
        self.scroll_offset.1 = (self.scroll_offset.1 + remaining.1).max(0.0);
    }

    /// Fold one dispatch report into the action's
    /// accumulated report: mutation is sticky, the last
    /// requested navigation wins, `preventDefault` is
    /// sticky within the action sequence.
    fn merge_report(acc: &mut EventDispatchReport, next: EventDispatchReport) {
        acc.dom_mutated = acc.dom_mutated || next.dom_mutated;
        if next.requested_navigation.is_some() {
            acc.requested_navigation = next.requested_navigation;
            acc.requested_navigation_is_form = next.requested_navigation_is_form;
        }
        if next.requested_form_post.is_some() {
            acc.requested_form_post = next.requested_form_post;
        }
        acc.requested_history_push
            .extend(next.requested_history_push);
        if acc.requested_traversal.is_none() {
            acc.requested_traversal = next.requested_traversal;
        }
        if acc.requested_page_navigation.is_none() {
            acc.requested_page_navigation = next.requested_page_navigation;
        }
        acc.default_prevented = acc.default_prevented || next.default_prevented;
    }

    /// Rebuild the layout tree from the current document
    /// without advancing either epoch, so a handler
    /// mutation mid-action can be revalidated against
    /// fresh geometry/state before the next stage runs.
    fn refresh_layout_for_revalidation(&mut self) {
        self.layout_tree = SemanticExtractor::layout_document_with_diagnostics(
            &self.doc,
            self.viewport,
            self.epoch,
            &mut self.css_diagnostics,
        );
        self.layout_tree.layout_epoch = self.layout_epoch;
        self.layout_tree
            .apply_container_scroll(&self.container_scroll);
    }

    /// Full action precondition check (Dot #89 P2-01):
    /// password block, occlusion/clip/hidden/disabled
    /// actionability at the current epochs, click
    /// hit-test, typing role/readonly, select option.
    /// Run before dispatch and again after any handler
    /// stage that mutated the DOM, so a blur/focus/input
    /// handler cannot disable, hide, remove, retype, or
    /// occlude the target and still receive the main
    /// event or the submit default action.
    fn validate_action_target(
        &self,
        target_id: AgentNodeId,
        is_click: bool,
        is_type: bool,
        select_option: Option<&str>,
        geometry: bool,
        // Human takeover may click/focus a password
        // field; the agent never may.
        allow_password: bool,
    ) -> Result<dom_css::DomNodeId, ActionError> {
        let dom_id = self
            .doc
            .lookup_agent_node(target_id)
            .ok_or(ActionError::NodeNotFound(target_id))?;
        if !allow_password
            && matches!(
                self.doc.get(dom_id).role,
                Some(SemanticRole::TextInput { is_password: true })
            )
        {
            return Err(ActionError::SensitiveFieldBlocked(target_id));
        }
        if !geometry {
            // Post-main-event stages (change/submit):
            // geometry may legitimately move (the focused
            // target is revealed after commit), but safety
            // state must still hold.
            if self.doc.is_disabled(dom_id) {
                return Err(ActionError::NodeDisabled(target_id));
            }
            if let Some(b) = self
                .layout_tree
                .boxes
                .iter()
                .find(|b| b.agent_id == Some(target_id))
            {
                if b.style.display_none || b.style.visibility_hidden || b.style.aria_hidden {
                    return Err(ActionError::NodeHidden(target_id));
                }
                if b.disabled {
                    return Err(ActionError::NodeDisabled(target_id));
                }
            } else {
                return Err(ActionError::NodeNotFound(target_id));
            }
        }
        if geometry {
            let actionability = check_actionability_epochs(
                &self.layout_tree,
                SnapshotEpochs {
                    dom: self.epoch,
                    layout: self.layout_epoch,
                },
                target_id,
                self.viewport,
                self.scroll_offset,
            );
            match actionability {
                Actionability::Actionable { point } => {
                    if is_click {
                        let paint_list =
                            build_paint_list(&self.layout_tree, self.viewport, self.scroll_offset);
                        let target_box_id = self
                            .layout_tree
                            .boxes
                            .iter()
                            .find(|b| b.agent_id == Some(target_id))
                            .map(|b| b.id)
                            .ok_or(ActionError::NodeNotFound(target_id))?;
                        match hit_test_topmost(&paint_list, point.0, point.1) {
                            Some(hit)
                                if self
                                    .layout_tree
                                    .is_ancestor_or_self(target_box_id, hit.box_id) => {}
                            Some(hit) => {
                                return Err(ActionError::NodeOccluded {
                                    target: target_id,
                                    occluded_by: hit.agent_id,
                                });
                            }
                            None => {
                                return Err(ActionError::NodeOccluded {
                                    target: target_id,
                                    occluded_by: None,
                                });
                            }
                        }
                    }
                }
                Actionability::Occluded { by } => {
                    return Err(ActionError::NodeOccluded {
                        target: target_id,
                        occluded_by: by,
                    });
                }
                Actionability::Offscreen | Actionability::ZeroArea => {
                    return Err(ActionError::NodeOffscreen(target_id));
                }
                Actionability::Clipped => return Err(ActionError::NodeClipped(target_id)),
                Actionability::Hidden => return Err(ActionError::NodeHidden(target_id)),
                Actionability::Disabled => return Err(ActionError::NodeDisabled(target_id)),
                Actionability::NotInteractive => {
                    return Err(ActionError::NodeNotInteractive(target_id));
                }
                Actionability::StaleEpoch { expected, actual } => {
                    return Err(ActionError::StaleEpoch { expected, actual });
                }
                Actionability::StaleLayoutEpoch { expected, actual } => {
                    return Err(ActionError::StaleLayoutEpoch { expected, actual });
                }
                Actionability::UnverifiedBudgetExhausted => {
                    return Err(ActionError::NodeOccluded {
                        target: target_id,
                        occluded_by: None,
                    });
                }
            }
        }
        if is_type {
            if !matches!(
                self.doc.get(dom_id).role,
                Some(SemanticRole::TextInput { .. } | SemanticRole::TextArea)
            ) {
                return Err(ActionError::NodeNotInteractive(target_id));
            }
            if self.doc.is_readonly(dom_id) {
                return Err(ActionError::NodeReadOnly(target_id));
            }
        }
        if let Some(option_value) = select_option {
            // Enabled options only (ADR-0081): a disabled
            // option / optgroup option is not selectable.
            let offered = self
                .doc
                .select_options(dom_id)
                .iter()
                .any(|(v, _, disabled, _)| v == option_value && !disabled);
            if !offered {
                return Err(ActionError::InvalidOption(target_id));
            }
        }
        Ok(dom_id)
    }

    /// Revalidate after a handler stage mutated the DOM.
    /// On refusal the mutation is committed (one epoch
    /// advance) before returning the error, so the
    /// published state never lags the document.
    fn revalidate_after_handler(
        &mut self,
        target_id: AgentNodeId,
        is_click: bool,
        is_type: bool,
        select_option: Option<&str>,
        geometry: bool,
        allow_password: bool,
    ) -> Result<dom_css::DomNodeId, ActionError> {
        self.refresh_layout_for_revalidation();
        match self.validate_action_target(
            target_id,
            is_click,
            is_type,
            select_option,
            geometry,
            allow_password,
        ) {
            Ok(dom_id) => Ok(dom_id),
            Err(err) => {
                self.relayout_and_commit();
                Err(err)
            }
        }
    }

    /// Browser focus order (ADR-0073): blur the previously
    /// focused control (when it is a different node), then
    /// focus the target — before the click/input event
    /// itself. Already-focused targets fire neither event.
    /// A previously focused node without an agent id cannot
    /// receive a synthetic blur; the focus dispatch clears
    /// its flag regardless.
    fn dispatch_focus_transition(
        &mut self,
        target_id: AgentNodeId,
        validate: FocusValidation<'_>,
    ) -> Result<EventDispatchReport, ActionError> {
        let mut report = EventDispatchReport::default();
        let previous = self
            .doc
            .nodes
            .iter()
            .find(|n| n.focused)
            .and_then(|n| n.agent_id);
        if let Some(previous_id) = previous {
            if previous_id != target_id {
                let blur = self
                    .js
                    .dispatch_synthetic_event(
                        &mut self.doc,
                        SyntheticEvent::Blur {
                            target: previous_id,
                        },
                    )
                    .map_err(|_| ActionError::NodeNotFound(previous_id))?;
                Self::merge_report(&mut report, blur);
                // Intermediate revalidation (ADR-0075, Dot
                // #89 residual): a blur handler that
                // disables/hides/removes/occludes the next
                // target — or makes it readonly/password
                // for typing — must stop the focus event
                // itself, not just the main event after it.
                // Revalidation commits the mutation on
                // refusal; the error propagates unchanged.
                if report.dom_mutated {
                    self.revalidate_after_handler(
                        target_id,
                        validate.is_click,
                        validate.is_type,
                        validate.select_option,
                        true,
                        validate.allow_password,
                    )?;
                }
            }
        }
        let already_focused = self
            .doc
            .lookup_agent_node(target_id)
            .is_some_and(|dom_id| self.doc.get(dom_id).focused);
        if !already_focused {
            let focus = self
                .js
                .dispatch_synthetic_event(
                    &mut self.doc,
                    SyntheticEvent::Focus { target: target_id },
                )
                .map_err(|_| ActionError::NodeNotFound(target_id))?;
            Self::merge_report(&mut report, focus);
        }
        Ok(report)
    }

    /// True for a submit button: `input[type=submit]`, or
    /// a `button` whose type is absent/invalid/`submit`
    /// (the HTML default). Clicking one submits the
    /// enclosing form as the click's default action
    /// unless a handler prevented it (ADR-0073).
    /// Policy-relevant activation identity of a node:
    /// role, href, type, label text, submit-ness, and
    /// enclosing form action/method. Enter re-checks it
    /// after keydown — a handler that retargets focus or
    /// rewrites the action must not inherit the approval
    /// granted for the observed node.
    fn activation_identity(&self, dom_id: dom_css::DomNodeId) -> ActivationIdentity {
        let mut form = None;
        let mut cursor = self.doc.get(dom_id).parent;
        while let Some(id) = cursor {
            if matches!(&self.doc.get(id).kind, dom_css::NodeKind::Element { tag, .. } if tag == "form")
            {
                form = Some(FormIdentity {
                    form_node: id.0,
                    action: self.doc.get_attribute(id, "action"),
                    method: self.doc.get_attribute(id, "method"),
                    enctype: self.doc.get_attribute(id, "enctype"),
                    fields: self.form_fields_fingerprint(id),
                    // Same entry list dispatch will
                    // serialize, effective submitter
                    // included (Dot #114 loop1 P2).
                    submitted: self
                        .doc
                        .form_data_entries_with_submitter(
                            id,
                            self.doc.effective_submitter(id, dom_id).submitter(),
                        )
                        .into_iter()
                        .map(|e| (e.node.0, e.name, e.value))
                        .collect(),
                });
                break;
            }
            cursor = self.doc.get(id).parent;
        }
        let tag = match &self.doc.get(dom_id).kind {
            dom_css::NodeKind::Element { tag, .. } => Some(tag.clone()),
            _ => None,
        };
        ActivationIdentity {
            tag,
            role: self.doc.get(dom_id).role,
            // ADR-0090: same shared computation the
            // snapshot name comes from — parity by
            // construction, not by parallel formulas.
            accessible_name: self.doc.accessible_name(dom_id),
            href: self.doc.get_attribute(dom_id, "href"),
            control_type: self.doc.get_attribute(dom_id, "type"),
            name: self.doc.get_attribute(dom_id, "name"),
            value_attr: self.doc.get_attribute(dom_id, "value"),
            live_value: self.doc.get(dom_id).value.clone(),
            checked: self.doc.get(dom_id).checked,
            disabled: self.doc.is_disabled(dom_id),
            target: self.doc.get_attribute(dom_id, "target"),
            formaction: self.doc.get_attribute(dom_id, "formaction"),
            formmethod: self.doc.get_attribute(dom_id, "formmethod"),
            formenctype: self.doc.get_attribute(dom_id, "formenctype"),
            formtarget: self.doc.get_attribute(dom_id, "formtarget"),
            submit_control: self.is_submit_control(dom_id),
            form,
        }
    }

    fn form_fields_fingerprint(&self, form_id: dom_css::DomNodeId) -> Vec<FormFieldIdentity> {
        let mut fields = Vec::new();
        let mut stack: Vec<dom_css::DomNodeId> = self
            .doc
            .get(form_id)
            .children
            .iter()
            .rev()
            .copied()
            .collect();
        let mut steps = 0usize;
        while let Some(id) = stack.pop() {
            steps += 1;
            if steps > self.doc.nodes.len() || id.0 >= self.doc.nodes.len() {
                continue;
            }
            let children = self.doc.get(id).children.clone();
            if let dom_css::NodeKind::Element { tag, attrs } = &self.doc.get(id).kind {
                if matches!(tag.as_str(), "input" | "textarea" | "select" | "button") {
                    let control_type = attrs.get("type").cloned();
                    let is_password = control_type
                        .as_deref()
                        .is_some_and(|t| t.eq_ignore_ascii_case("password"));
                    // Both live value and value attribute:
                    // a handler rewriting either changes
                    // what would be submitted/observed.
                    let value = if is_password {
                        String::new()
                    } else if tag == "select" {
                        format!("{}|{:?}", self.doc.select_value(id), self.doc.get(id).value)
                    } else {
                        format!("{:?}|{:?}", self.doc.get(id).value, attrs.get("value"))
                    };
                    fields.push(FormFieldIdentity {
                        node: id.0,
                        tag: tag.clone(),
                        control_type,
                        name: attrs.get("name").cloned(),
                        value,
                        checked: self.doc.get(id).checked,
                        disabled: self.doc.is_disabled(id),
                    });
                }
            }
            stack.extend(children.iter().rev().copied());
        }
        fields
    }

    fn is_submit_control(&self, dom_id: dom_css::DomNodeId) -> bool {
        // Shared dom_css definition (Dot #114 loop1).
        self.doc.is_submit_control(dom_id)
    }

    /// Minimal scroll-into-view (ADR-0073): adjust the
    /// scroll containers that clip `target_box_id`
    /// (innermost first, from its paint clip stack), then
    /// the document, by the smallest amount that reveals
    /// the box. Shared by `ScrollToNode` and the
    /// post-action focused-target reveal; the caller
    /// commits the layout. Fixed/top-layer boxes already
    /// live in viewport space and are left alone.
    fn reveal_box(&mut self, target_box_id: LayoutBoxId) {
        self.reveal_box_aligned(
            target_box_id,
            ScrollAlignment::Nearest,
            ScrollAlignment::Nearest,
        );
    }

    /// Aligned scroll-into-view (ADR-0083): like
    /// `reveal_box`, but each axis places the target at
    /// the requested alignment inside every scroll
    /// container (innermost first) and finally the
    /// viewport. `Nearest` reproduces the minimal reveal
    /// exactly; `Start`/`Center`/`End` move even an
    /// already-visible target. Fixed boxes are left
    /// alone; focus never changes here.
    fn reveal_box_aligned(
        &mut self,
        target_box_id: LayoutBoxId,
        block: ScrollAlignment,
        inline: ScrollAlignment,
    ) {
        let target = self.layout_tree.get(target_box_id);
        if target.in_fixed_subtree {
            return;
        }
        let border_box = target.border_box;
        let container_owners: Vec<_> =
            build_paint_list(&self.layout_tree, self.viewport, self.scroll_offset)
                .iter()
                .find(|item| item.box_id == target_box_id)
                .map(|item| {
                    item.clip_stack
                        .iter()
                        .rev()
                        .map(|entry| entry.owner)
                        .filter(|owner| self.layout_tree.get(*owner).is_scroll_container())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
        for owner in container_owners {
            let paint_list = build_paint_list(&self.layout_tree, self.viewport, self.scroll_offset);
            let Some(item) = paint_list.iter().find(|item| item.box_id == target_box_id) else {
                break;
            };
            let Some(clip) = item
                .clip_stack
                .iter()
                .find(|entry| entry.owner == owner)
                .map(|entry| entry.rect)
            else {
                continue;
            };
            let vp = item.viewport_rect;
            let container = self.layout_tree.get(owner);
            let Some(agent_id) = container.agent_id else {
                continue;
            };
            let current = container.clamped_scroll_offset();
            let max = container.max_scroll_offset;
            let mut next = current;
            if container.overflow[0].is_scrollable() {
                let shift = aligned_shift(inline, vp.x, vp.width, clip.x, clip.width);
                next.0 = (current.0 - shift).clamp(0.0, max.0.max(0.0));
            }
            if container.overflow[1].is_scrollable() {
                let shift = aligned_shift(block, vp.y, vp.height, clip.y, clip.height);
                next.1 = (current.1 - shift).clamp(0.0, max.1.max(0.0));
            }
            self.container_scroll.insert(agent_id, next);
            if let Some(b) = self.layout_tree.boxes.iter_mut().find(|b| b.id == owner) {
                b.scroll_offset = next;
            }
        }
        let (mut ox, mut oy) = self.scroll_offset;
        let final_item = build_paint_list(&self.layout_tree, self.viewport, self.scroll_offset)
            .into_iter()
            .find(|item| item.box_id == target_box_id);
        match &final_item {
            Some(item) => {
                let vp = item.viewport_rect;
                ox -= aligned_shift(inline, vp.x, border_box.width, 0.0, self.viewport.width);
                oy -= aligned_shift(block, vp.y, border_box.height, 0.0, self.viewport.height);
            }
            None => {
                // No paint item: align from document
                // coordinates. Nearest keeps the current
                // offset when the box already fits inside
                // it (the pre-ADR-0083 minimal reveal).
                let nearest_start = |start: f32, size: f32, offset: f32, viewport: f32| {
                    if size >= viewport || start < offset {
                        0.0
                    } else if start + size > offset + viewport {
                        viewport - size
                    } else {
                        start - offset
                    }
                };
                ox = border_box.x
                    - match aligned_target_start(inline, border_box.width, 0.0, self.viewport.width)
                    {
                        Some(desired) => desired,
                        None => {
                            nearest_start(border_box.x, border_box.width, ox, self.viewport.width)
                        }
                    };
                oy = border_box.y
                    - match aligned_target_start(
                        block,
                        border_box.height,
                        0.0,
                        self.viewport.height,
                    ) {
                        Some(desired) => desired,
                        None => {
                            nearest_start(border_box.y, border_box.height, oy, self.viewport.height)
                        }
                    };
            }
        }
        self.scroll_offset = (ox.max(0.0), oy.max(0.0));
    }

    /// Resolve a fragment against the freshly rebuilt layout, before
    /// extracting the snapshot. DOM identity also covers non-agent nodes.
    fn scroll_to_fragment(&mut self, raw: &str) {
        if raw.is_empty() {
            self.scroll_offset = (0.0, 0.0);
            return;
        }
        let fragment = decode_fragment(raw);
        let target = self
            .doc
            .get_element_by_id(&fragment)
            .or_else(|| self.doc.get_anchor_by_name(&fragment));
        let Some(target) = target else {
            if fragment.eq_ignore_ascii_case("top") {
                self.scroll_offset = (0.0, 0.0);
            }
            return;
        };
        let Some(target_box) = self
            .layout_tree
            .boxes
            .iter()
            .find(|b| b.dom_node_id == Some(target))
        else {
            return;
        };
        let mut ancestors = std::iter::successors(Some(target_box), |b| {
            b.parent.map(|id| self.layout_tree.get(id))
        });
        if ancestors.any(|b| b.style.display_none) {
            return;
        }
        self.reveal_box_aligned(
            target_box.id,
            ScrollAlignment::Start,
            ScrollAlignment::Start,
        );
    }

    /// True when `target_box_id` paints fully inside the
    /// viewport and its clip stack (or is larger than the
    /// viewport with its top-left visible). The
    /// post-action reveal runs only when this is false,
    /// so an action that does not move the focused
    /// target never scrolls.
    fn box_fully_visible(&self, target_box_id: LayoutBoxId) -> bool {
        let paint_list = build_paint_list(&self.layout_tree, self.viewport, self.scroll_offset);
        let Some(item) = paint_list.iter().find(|item| item.box_id == target_box_id) else {
            return false;
        };
        let vp = item.viewport_rect;
        let clipped = item.clipped_viewport_rect;
        if clipped.width <= 0.0 || clipped.height <= 0.0 {
            return false;
        }
        let x_visible = if vp.width >= self.viewport.width {
            vp.x <= 0.0 && vp.x + vp.width >= self.viewport.width
        } else {
            vp.x >= 0.0 && vp.x + vp.width <= self.viewport.width
        };
        let y_visible = if vp.height >= self.viewport.height {
            vp.y <= 0.0 && vp.y + vp.height >= self.viewport.height
        } else {
            vp.y >= 0.0 && vp.y + vp.height <= self.viewport.height
        };
        // Clipping by an ancestor counts as not fully
        // visible even inside the viewport.
        let unclipped = (clipped.width - vp.width).abs() < 0.5
            && (clipped.height - vp.height).abs() < 0.5
            && (clipped.x - vp.x).abs() < 0.5
            && (clipped.y - vp.y).abs() < 0.5;
        x_visible && y_visible && unclipped
    }

    /// Policy-gated history traversal (ADR-0082/0088).
    /// The peeked target URL and its same-document flag
    /// are bound into the message; any mismatch with the
    /// live entry refuses to move and answers with the
    /// current document (fail-closed TOCTOU guard).
    /// Same-document: no fetch — save scroll, move the
    /// cursor, restore the entry scroll, sync JS, dispatch
    /// `popstate` with the entry state, commit one epoch.
    /// Cross-document: peek, fetch, cursor lands inside
    /// `navigate_to` only on success; a failed fetch
    /// answers NavigationFailed with document and cursor
    /// preserved. `about:blank` restores locally.
    async fn traverse_history(
        &mut self,
        stream: &mut TcpStream,
        direction: HistoryDirection,
        expected_target: Option<String>,
        expected_same_document: bool,
        response_id: Option<RequestId>,
    ) {
        let peeked = match direction {
            HistoryDirection::Back => self.nav_history.peek_back_entry().cloned(),
            HistoryDirection::Forward => self.nav_history.peek_forward_entry().cloned(),
        };
        let same_document = peeked
            .as_ref()
            .is_some_and(|entry| self.entry_is_same_document(entry));
        if peeked.as_ref().map(|e| e.url.clone()) != expected_target
            || same_document != expected_same_document
        {
            self.send_navigation_committed_reply(stream, response_id)
                .await;
            return;
        }
        let Some(entry) = peeked else {
            self.send_navigation_committed_reply(stream, response_id)
                .await;
            return;
        };
        if same_document {
            let old_url = self.doc.url.clone();
            self.save_current_scroll_state();
            match direction {
                HistoryDirection::Back => {
                    self.nav_history.go_back();
                }
                HistoryDirection::Forward => {
                    self.nav_history.go_forward();
                }
            }
            self.doc.url = entry.url.clone();
            self.scroll_offset = entry.scroll;
            self.container_scroll = entry.container_scroll.clone();
            self.sync_js_history();
            // Popstate handlers render the landed route,
            // then hashchange fires when the fragment
            // changed (ADR-0091 ordering); one history
            // mutation across both handlers is honoured
            // (shared JS budget) and queued requests
            // commit inside the relayout below,
            // re-validated like any other push.
            let hashchange = (fragment_of(&old_url) != fragment_of(&entry.url))
                .then(|| (old_url, entry.url.clone()));
            let _report = self.js.dispatch_popstate(
                &mut self.doc,
                entry.state_for(&entry.url).as_deref(),
                hashchange
                    .as_ref()
                    .map(|(old, new)| (old.as_str(), new.as_str())),
            );
            let (new_epoch, _) = self.relayout_and_commit();
            if let Some(req_id) = response_id {
                let envelope = IpcEnvelope {
                    tab_id: self.tab_id,
                    request_id: Some(req_id),
                    payload: RendererToShell::NavigationCommitted {
                        url: self.doc.url.clone(),
                        title: TaintedText::from_untrusted(self.doc.title.clone()),
                        epoch: new_epoch,
                        layout_epoch: self.layout_epoch,
                        navigation_id: self.navigation_id,
                    },
                };
                let _ = self.write_reply(stream, envelope).await;
            }
            self.push_frame_presented(stream).await;
            return;
        }
        if entry.url == "about:blank" {
            self.restore_about_blank(stream, response_id, entry.scroll)
                .await;
            match direction {
                HistoryDirection::Back => {
                    self.nav_history.go_back();
                }
                HistoryDirection::Forward => {
                    self.nav_history.go_forward();
                }
            }
            self.sync_js_history();
            return;
        }
        if !is_http_url(&entry.url) {
            self.send_navigation_committed_reply(stream, response_id)
                .await;
            return;
        }
        let target_cursor = match direction {
            HistoryDirection::Back => self.nav_history.cursor() - 1,
            HistoryDirection::Forward => self.nav_history.cursor() + 1,
        };
        if self
            .navigate_to(
                stream,
                &entry.url,
                None,
                response_id,
                HistoryMode::Traverse {
                    restore_scroll: entry.scroll,
                    state: entry.state.clone(),
                    state_origin: entry.state_origin.clone(),
                    target_cursor,
                },
            )
            .await
            .is_none()
        {
            self.send_navigation_failed_reply(stream, response_id).await;
        } else {
            self.sync_js_history();
        }
    }

    /// Human takeover click on `target` (already
    /// hit-tested by the caller): the same handler-stage
    /// revalidation as agent actions (Dot #89 loop 2
    /// P2-02) — a blur/focus handler that disables,
    /// hides, removes, or occludes the target stops the
    /// click, and a click handler that invalidates the
    /// submit control stops the submit default action.
    /// Every error path after a handler ran commits the
    /// mutation (P2-01). Password fields may be clicked
    /// by the human. No ADR-0086 link recheck here: the
    /// human is the approving principal, so a handler
    /// rewriting `href` before the human's click
    /// navigates as a browser would — the recheck binds
    /// agent actions to the destination policy approved
    /// (same distinction as ADR-0085 form submission).
    fn human_pointer_click(&mut self, target: AgentNodeId) -> HumanOutcome {
        let epoch_before_focus = self.epoch;
        let mut report = match self.dispatch_focus_transition(
            target,
            FocusValidation {
                is_click: true,
                is_type: false,
                select_option: None,
                allow_password: true,
            },
        ) {
            Ok(report) => report,
            Err(_) => {
                // Intermediate blur revalidation already
                // committed on refusal (ADR-0075); commit
                // here only if it did not.
                if self.epoch == epoch_before_focus {
                    self.relayout_and_commit();
                }
                return HumanOutcome::Committed;
            }
        };
        if report.dom_mutated
            && self
                .revalidate_after_handler(target, true, false, None, true, true)
                .is_err()
        {
            // Revalidation already committed the mutation.
            return HumanOutcome::Committed;
        }
        let submit_control = self
            .doc
            .lookup_agent_node(target)
            .is_some_and(|dom_id| self.is_submit_control(dom_id));
        let click_report = match self
            .js
            .dispatch_synthetic_event(&mut self.doc, SyntheticEvent::Click { target })
        {
            Ok(report) => report,
            Err(_) => {
                self.relayout_and_commit();
                return HumanOutcome::Committed;
            }
        };
        let default_prevented = click_report.default_prevented;
        Self::merge_report(&mut report, click_report);
        if submit_control && !default_prevented {
            if report.dom_mutated {
                match self.revalidate_after_handler(target, true, false, None, false, true) {
                    Ok(dom_id) if self.is_submit_control(dom_id) => {}
                    Ok(_) => {
                        self.relayout_and_commit();
                        return HumanOutcome::Committed;
                    }
                    Err(_) => return HumanOutcome::Committed,
                }
            }
            if let Ok(submit_report) = self
                .js
                .dispatch_synthetic_event(&mut self.doc, SyntheticEvent::Submit { target })
            {
                Self::merge_report(&mut report, submit_report);
            }
        }
        if let Some(request) = NavigationRequest::from_report(&report) {
            return HumanOutcome::Navigation(request);
        }
        self.relayout_and_commit();
        HumanOutcome::Committed
    }

    /// Human takeover key on the focused node. Typing
    /// and Backspace act only on text inputs/textareas
    /// (Dot #89 loop 2 P3 role guard — a focused button,
    /// link, or generic node must not gain a value);
    /// password fields are allowed for the human.
    /// Readonly/disabled fields refuse typing; Enter in
    /// a readonly single-line field still submits, as in
    /// a browser, and Enter in a textarea inserts a
    /// newline instead of submitting. Error paths after
    /// a dispatch commit the mutation (P2-01).
    fn human_key_input(&mut self, key: &str) -> HumanOutcome {
        let Some((dom_id, target)) = self
            .doc
            .nodes
            .iter()
            .find(|n| n.focused && n.agent_id.is_some())
            .map(|n| (n.id, n.agent_id.expect("focused node has an agent id")))
        else {
            return HumanOutcome::Nothing;
        };
        if self.doc.is_disabled(dom_id) {
            return HumanOutcome::Nothing;
        }
        let role = self.doc.get(dom_id).role;
        let is_text_input = matches!(role, Some(SemanticRole::TextInput { .. }));
        let is_textarea = matches!(role, Some(SemanticRole::TextArea));
        if !is_text_input && !is_textarea {
            return HumanOutcome::Nothing;
        }
        let readonly = self.doc.is_readonly(dom_id);
        let current_value = |state: &RendererState| {
            state.doc.get(dom_id).value.clone().unwrap_or_else(|| {
                if is_textarea {
                    state.doc.inner_text(dom_id)
                } else {
                    String::new()
                }
            })
        };
        let dispatch_input = |state: &mut RendererState, value: String| {
            match state.js.dispatch_synthetic_event(
                &mut state.doc,
                SyntheticEvent::Input {
                    target,
                    new_value: value,
                },
            ) {
                Ok(_) | Err(_) => {
                    // Commit on success and on error alike:
                    // an input handler may have mutated
                    // before the dispatch reported failure.
                    state.relayout_and_commit();
                    HumanOutcome::Committed
                }
            }
        };
        match key {
            "Enter" if is_text_input => {
                match self
                    .js
                    .dispatch_synthetic_event(&mut self.doc, SyntheticEvent::Submit { target })
                {
                    Ok(report) => match NavigationRequest::from_report(&report) {
                        Some(request) => HumanOutcome::Navigation(request),
                        None => {
                            self.relayout_and_commit();
                            HumanOutcome::Committed
                        }
                    },
                    Err(_) => {
                        self.relayout_and_commit();
                        HumanOutcome::Committed
                    }
                }
            }
            "Enter" if is_textarea && !readonly => {
                let mut value = current_value(self);
                value.push('\n');
                dispatch_input(self, value)
            }
            "Backspace" if !readonly => {
                let mut value = current_value(self);
                value.pop();
                dispatch_input(self, value)
            }
            _ if key.chars().count() == 1 && !readonly => {
                let mut value = current_value(self);
                value.push_str(key);
                dispatch_input(self, value)
            }
            _ => HumanOutcome::Nothing,
        }
    }

    /// Sequential focus order (ADR-0081): positive
    /// `tabindex` first (ascending, then document order),
    /// then document order. Disabled, hidden
    /// (display/visibility/aria/opacity), clipped and
    /// occluded controls are skipped; offscreen controls
    /// stay (Tab reveals them, as a browser does). A
    /// radio group contributes one stop: the checked
    /// radio, else the first of the group. Password
    /// fields are never a Tab stop for the agent.
    fn sequential_focus_order(&self) -> Vec<AgentNodeId> {
        let mut candidates: Vec<(i64, usize, AgentNodeId)> = Vec::new();
        let mut radio_groups: std::collections::HashMap<String, AgentNodeId> =
            std::collections::HashMap::new();
        let mut boxes: Vec<_> = self.layout_tree.boxes.iter().collect();
        boxes.sort_by_key(|b| b.doc_order);
        for b in boxes {
            let Some(agent_id) = b.agent_id else { continue };
            let Some(dom_id) = self.doc.lookup_agent_node(agent_id) else {
                continue;
            };
            let node = self.doc.get(dom_id);
            let tabindex = self
                .doc
                .get_attribute(dom_id, "tabindex")
                .and_then(|v| v.trim().parse::<i64>().ok());
            if tabindex.is_some_and(|t| t < 0) {
                continue;
            }
            let focusable_role = matches!(
                b.role,
                Some(
                    SemanticRole::Button
                        | SemanticRole::Link
                        | SemanticRole::TextInput { is_password: false }
                        | SemanticRole::TextArea
                        | SemanticRole::Checkbox
                        | SemanticRole::Radio
                        | SemanticRole::Select
                )
            );
            if !focusable_role && tabindex.is_none() {
                continue;
            }
            if b.disabled || self.doc.is_disabled(dom_id) {
                continue;
            }
            if b.style.display_none
                || b.style.visibility_hidden
                || b.style.aria_hidden
                || b.style.effective_opacity < TaintFilterConfig::default().min_opacity
            {
                continue;
            }
            match check_actionability_epochs(
                &self.layout_tree,
                SnapshotEpochs {
                    dom: self.epoch,
                    layout: self.layout_epoch,
                },
                agent_id,
                self.viewport,
                self.scroll_offset,
            ) {
                Actionability::Actionable { .. } | Actionability::Offscreen => {}
                _ => continue,
            }
            if matches!(b.role, Some(SemanticRole::Radio)) {
                let name = self.doc.get_attribute(dom_id, "name").unwrap_or_default();
                if !name.is_empty() {
                    match radio_groups.get(&name) {
                        None => {
                            radio_groups.insert(name, agent_id);
                        }
                        Some(existing) => {
                            // Checked radio wins the group stop.
                            if node.checked == Some(true) {
                                candidates.retain(|(_, _, id)| id != existing);
                                radio_groups.insert(name, agent_id);
                            } else {
                                continue;
                            }
                        }
                    }
                }
            }
            let order_key = match tabindex {
                Some(t) if t > 0 => t,
                _ => i64::MAX,
            };
            candidates.push((order_key, b.doc_order, agent_id));
        }
        candidates.sort_by_key(|(t, doc_order, _)| (*t, *doc_order));
        candidates.into_iter().map(|(_, _, id)| id).collect()
    }

    /// Agent keyboard action (ADR-0081). Keydown fires
    /// first on the focused node; `preventDefault()`
    /// cancels the default. Defaults: Tab/Shift+Tab move
    /// focus (wrapping, revealing offscreen targets),
    /// Enter activates button/link/checkbox/radio,
    /// submits from a text field, inserts a newline in a
    /// textarea, and advances a select to its next
    /// enabled option; Escape closes an open dialog
    /// ancestor (or the topmost open dialog) else blurs.
    /// A focused password field refuses every key.
    async fn execute_press_key(
        &mut self,
        stream: &mut TcpStream,
        key: ipc_proto::messages::KeyboardKey,
    ) -> Result<ActionOutcome, ActionError> {
        use ipc_proto::messages::KeyboardKey;
        let focused = self
            .doc
            .nodes
            .iter()
            .find(|n| n.focused && n.agent_id.is_some())
            .map(|n| (n.id, n.agent_id.expect("focused agent id")));
        if let Some((dom_id, agent_id)) = focused {
            if matches!(
                self.doc.get(dom_id).role,
                Some(SemanticRole::TextInput { is_password: true })
            ) {
                return Err(ActionError::SensitiveFieldBlocked(agent_id));
            }
        }
        // Observed activation identity for Enter (Dot
        // #105 P1): policy approved this focused node;
        // keydown must not swap it.
        let observed_activation = if matches!(key, KeyboardKey::Enter | KeyboardKey::Space) {
            focused.map(|(dom_id, agent_id)| (agent_id, self.activation_identity(dom_id)))
        } else {
            None
        };
        // Link-recheck baseline (ADR-0086): the exact
        // link-activation destination policy evaluated
        // for the focused node, captured before the
        // keydown handler runs. The identity recheck
        // covers the focused node's own href; this also
        // covers an ancestor anchor when Enter activates
        // a descendant control inside a link, and a
        // handler adding an href where none was evaluated.
        let observed_link = if matches!(key, KeyboardKey::Enter | KeyboardKey::Space) {
            focused.and_then(|(dom_id, _)| link_activation_href(&self.doc, dom_id))
        } else {
            None
        };
        // Provenance of a GET navigation reported by the
        // Enter activation: a submit dispatch's
        // destination is a form submission (ADR-0085
        // recheck), anything else is the click's link
        // destination (ADR-0086 recheck below).
        let mut submit_navigation: Option<String> = None;
        let mut report = EventDispatchReport::default();
        if let Some((_, agent_id)) = focused {
            let keydown = self
                .js
                .dispatch_synthetic_event(
                    &mut self.doc,
                    SyntheticEvent::KeyDown {
                        target: agent_id,
                        key: key.dom_key(),
                        shift: key.shift(),
                    },
                )
                .map_err(|_| {
                    self.relayout_and_commit();
                    ActionError::NodeNotFound(agent_id)
                })?;
            let prevented = keydown.default_prevented;
            Self::merge_report(&mut report, keydown);
            if prevented {
                let (new_epoch, _) = self.relayout_and_commit();
                return Ok(ActionOutcome {
                    new_epoch,
                    new_layout_epoch: self.layout_epoch,
                    navigation: NavigationOutcome::NotTriggered,
                    focused_node: focused.map(|(_, id)| id),
                });
            }
            if report.dom_mutated {
                self.refresh_layout_for_revalidation();
            }
        }
        // Re-resolve focus after keydown handlers.
        let focused = self
            .doc
            .nodes
            .iter()
            .find(|n| n.focused && n.agent_id.is_some())
            .map(|n| (n.id, n.agent_id.expect("focused agent id")));
        if let Some((dom_id, agent_id)) = focused {
            if matches!(
                self.doc.get(dom_id).role,
                Some(SemanticRole::TextInput { is_password: true })
            ) {
                self.relayout_and_commit();
                return Err(ActionError::SensitiveFieldBlocked(agent_id));
            }
        }
        if let Some((observed_id, identity)) = &observed_activation {
            let unchanged = focused.is_some_and(|(dom_id, agent_id)| {
                agent_id == *observed_id && self.activation_identity(dom_id) == *identity
            });
            if !unchanged {
                self.relayout_and_commit();
                return Err(ActionError::NodeNotInteractive(*observed_id));
            }
            // Revalidate safety state after keydown
            // (disabled/hidden/removed/password).
            if report.dom_mutated {
                self.revalidate_after_handler(*observed_id, true, false, None, false, false)?;
            }
        }
        match key {
            KeyboardKey::Tab | KeyboardKey::ShiftTab => {
                let order = self.sequential_focus_order();
                if !order.is_empty() {
                    let current = focused.and_then(|(_, id)| order.iter().position(|x| *x == id));
                    let next = match (current, key) {
                        (Some(i), KeyboardKey::Tab) => order[(i + 1) % order.len()],
                        (Some(0), KeyboardKey::ShiftTab) => order[order.len() - 1],
                        (Some(i), KeyboardKey::ShiftTab) => order[i - 1],
                        (None, KeyboardKey::Tab) => order[0],
                        (None, KeyboardKey::ShiftTab) => order[order.len() - 1],
                        _ => unreachable!(),
                    };
                    if focused.map(|(_, id)| id) != Some(next) {
                        // Reveal before focus validation: an
                        // offscreen Tab stop scrolls into
                        // view instead of refusing.
                        if let Some(box_id) = self
                            .layout_tree
                            .boxes
                            .iter()
                            .find(|b| b.agent_id == Some(next))
                            .map(|b| b.id)
                        {
                            if !self.box_fully_visible(box_id) {
                                self.reveal_box(box_id);
                                self.commit_layout(false);
                            }
                        }
                        let transition = self.dispatch_focus_transition(
                            next,
                            FocusValidation {
                                is_click: false,
                                is_type: false,
                                select_option: None,
                                allow_password: false,
                            },
                        );
                        match transition {
                            Ok(r) => Self::merge_report(&mut report, r),
                            Err(err) => {
                                self.relayout_and_commit();
                                return Err(err);
                            }
                        }
                    }
                }
            }
            KeyboardKey::Escape => {
                // Close the focused node's open dialog
                // ancestor, else the last open dialog in
                // document order, else blur.
                let mut dialog: Option<dom_css::DomNodeId> = None;
                if let Some((dom_id, _)) = focused {
                    let mut cursor = Some(dom_id);
                    while let Some(id) = cursor {
                        if matches!(&self.doc.get(id).kind, dom_css::NodeKind::Element { tag, attrs } if tag == "dialog" && attrs.contains_key("open"))
                        {
                            dialog = Some(id);
                            break;
                        }
                        cursor = self.doc.get(id).parent;
                    }
                }
                if dialog.is_none() {
                    dialog = self.doc.nodes.iter().rev().find_map(|n| {
                        if matches!(&n.kind, dom_css::NodeKind::Element { tag, attrs } if tag == "dialog" && attrs.contains_key("open"))
                        {
                            Some(n.id)
                        } else {
                            None
                        }
                    });
                }
                if let Some(dialog_id) = dialog {
                    self.doc.remove_attribute(dialog_id, "open");
                    report.dom_mutated = true;
                }
                if let Some((_, agent_id)) = focused {
                    if let Ok(blur) = self.js.dispatch_synthetic_event(
                        &mut self.doc,
                        SyntheticEvent::Blur { target: agent_id },
                    ) {
                        Self::merge_report(&mut report, blur);
                    }
                }
            }
            KeyboardKey::Enter | KeyboardKey::Space => {
                if let Some((dom_id, agent_id)) = focused {
                    if self.doc.is_disabled(dom_id) {
                        self.relayout_and_commit();
                        return Err(ActionError::NodeDisabled(agent_id));
                    }
                    let role = self.doc.get(dom_id).role;
                    match role {
                        Some(SemanticRole::Link) if key == KeyboardKey::Space => {
                            // ADR-0090 defense in depth:
                            // policy already denies; Space
                            // never activates a link here.
                            self.relayout_and_commit();
                            return Err(ActionError::NodeNotInteractive(agent_id));
                        }
                        Some(
                            SemanticRole::Button
                            | SemanticRole::Link
                            | SemanticRole::Checkbox
                            | SemanticRole::Radio,
                        ) => {
                            let checked_before = self.doc.get(dom_id).checked;
                            let submit_control = self.is_submit_control(dom_id);
                            let click = self
                                .js
                                .dispatch_synthetic_event(
                                    &mut self.doc,
                                    SyntheticEvent::Click { target: agent_id },
                                )
                                .map_err(|_| {
                                    self.relayout_and_commit();
                                    ActionError::NodeNotFound(agent_id)
                                })?;
                            let prevented = click.default_prevented;
                            Self::merge_report(&mut report, click);
                            if !prevented
                                && checked_before.is_some()
                                && self.doc.get(dom_id).checked != checked_before
                            {
                                for event in ["input", "change"] {
                                    if let Ok(r) = self.js.dispatch_synthetic_event(
                                        &mut self.doc,
                                        SyntheticEvent::Notify {
                                            target: agent_id,
                                            event,
                                        },
                                    ) {
                                        Self::merge_report(&mut report, r);
                                    }
                                }
                            }
                            if submit_control && !prevented {
                                // Click-handler safeguards parity:
                                // a handler that disables/hides/
                                // retypes the submit control (or
                                // rewrites the form) stops submit.
                                if report.dom_mutated {
                                    let dom_id = self.revalidate_after_handler(
                                        agent_id, true, false, None, false, false,
                                    )?;
                                    if !self.is_submit_control(dom_id)
                                        || observed_activation.as_ref().is_some_and(
                                            |(_, identity)| {
                                                self.activation_identity(dom_id) != *identity
                                            },
                                        )
                                    {
                                        self.relayout_and_commit();
                                        return Err(ActionError::NodeNotInteractive(agent_id));
                                    }
                                }
                                if let Ok(r) = self.js.dispatch_synthetic_event(
                                    &mut self.doc,
                                    SyntheticEvent::Submit { target: agent_id },
                                ) {
                                    submit_navigation = r.requested_navigation.clone();
                                    Self::merge_report(&mut report, r);
                                }
                            }
                        }
                        Some(SemanticRole::TextInput { .. }) if key == KeyboardKey::Space => {
                            // Space never inserts text
                            // (TypeText policy bypass).
                            self.relayout_and_commit();
                            return Err(ActionError::NodeNotInteractive(agent_id));
                        }
                        Some(SemanticRole::TextInput { .. }) => {
                            if report.dom_mutated {
                                self.revalidate_after_handler(
                                    agent_id, false, false, None, false, false,
                                )?;
                            }
                            if let Ok(r) = self.js.dispatch_synthetic_event(
                                &mut self.doc,
                                SyntheticEvent::Submit { target: agent_id },
                            ) {
                                submit_navigation = r.requested_navigation.clone();
                                Self::merge_report(&mut report, r);
                            }
                        }
                        Some(SemanticRole::TextArea) if key == KeyboardKey::Space => {
                            self.relayout_and_commit();
                            return Err(ActionError::NodeNotInteractive(agent_id));
                        }
                        Some(SemanticRole::TextArea) => {
                            if !self.doc.is_readonly(dom_id) {
                                let mut value = self
                                    .doc
                                    .get(dom_id)
                                    .value
                                    .clone()
                                    .unwrap_or_else(|| self.doc.inner_text(dom_id));
                                value.push('\n');
                                if let Ok(r) = self.js.dispatch_synthetic_event(
                                    &mut self.doc,
                                    SyntheticEvent::Input {
                                        target: agent_id,
                                        new_value: value,
                                    },
                                ) {
                                    Self::merge_report(&mut report, r);
                                }
                            }
                        }
                        Some(SemanticRole::Select) => {
                            // Advance by option identity (#109):
                            // duplicate values must not cycle
                            // back to the first match.
                            if let Some(next) = self.doc.advance_select(dom_id) {
                                if let Ok(r) = self.js.dispatch_synthetic_event(
                                    &mut self.doc,
                                    SyntheticEvent::Input {
                                        target: agent_id,
                                        new_value: next.clone(),
                                    },
                                ) {
                                    Self::merge_report(&mut report, r);
                                }
                                if report.dom_mutated {
                                    self.revalidate_after_handler(
                                        agent_id,
                                        false,
                                        false,
                                        Some(&next),
                                        false,
                                        false,
                                    )?;
                                }
                                if let Ok(r) = self.js.dispatch_synthetic_event(
                                    &mut self.doc,
                                    SyntheticEvent::Change { target: agent_id },
                                ) {
                                    Self::merge_report(&mut report, r);
                                }
                            }
                        }
                        _ if key == KeyboardKey::Space => {
                            self.relayout_and_commit();
                            return Err(ActionError::NodeNotInteractive(agent_id));
                        }
                        _ => {}
                    }
                }
            }
        }
        // Dot #105 loop2 P2: navigation is the
        // consequential effect of Enter activation, so
        // re-check the complete identity after click /
        // submit handlers too — a handler that rewrites
        // href, form action, or a submitted field value
        // must not navigate under the old approval. The
        // focused toggle's own checked flip is the
        // intended default and is normalised out.
        if report.requested_traversal.is_none()
            && report.requested_page_navigation.is_none()
            && (report.requested_navigation.is_some() || report.requested_form_post.is_some())
        {
            if let Some((observed_id, identity)) = &observed_activation {
                let unchanged = self
                    .doc
                    .lookup_agent_node(*observed_id)
                    .is_some_and(|dom_id| {
                        let mut current = self.activation_identity(dom_id);
                        current.checked = identity.checked;
                        if let (Some(cur_form), Some(obs_form)) =
                            (&mut current.form, &identity.form)
                        {
                            for field in &mut cur_form.fields {
                                if field.node == dom_id.0 {
                                    if let Some(obs) =
                                        obs_form.fields.iter().find(|f| f.node == dom_id.0)
                                    {
                                        field.checked = obs.checked;
                                    }
                                }
                            }
                        }
                        // Focused toggle's intended flip
                        // also changes its submitted entry;
                        // normalise that one node out of
                        // both data sets.
                        let mut observed = identity.clone();
                        if let Some(form) = &mut current.form {
                            form.submitted.retain(|(node, _, _)| *node != dom_id.0);
                        }
                        if let Some(form) = &mut observed.form {
                            form.submitted.retain(|(node, _, _)| *node != dom_id.0);
                        }
                        current == observed
                    });
                if !unchanged {
                    self.relayout_and_commit();
                    return Err(ActionError::NodeNotInteractive(*observed_id));
                }
            }
        }
        // Link handler-rewrite recheck (ADR-0086): a
        // GET navigation that did not come from the
        // submit dispatch is the click's link
        // destination and must be exactly the one
        // policy evaluated before keydown — a keydown/
        // click handler rewriting an ancestor anchor's
        // href (or adding one) refuses before any
        // fetch; the mutation commits, document URL
        // and history stay untouched.
        if report.requested_traversal.is_none()
            && report.requested_page_navigation.is_none()
            && report.requested_form_post.is_none()
            && submit_navigation.is_none()
            && !link_destination_matches(&observed_link, report.requested_navigation.as_deref())
        {
            self.relayout_and_commit();
            let target = observed_activation
                .map(|(id, _)| id)
                .unwrap_or(AgentNodeId(0));
            return Err(ActionError::NodeNotInteractive(target));
        }
        // ADR-0089: a requested navigation that does
        // not commit (fetch failure, redirect/gate
        // refusal, over-cap POST backstop with no
        // request to send) is Failed, never a silent
        // NotTriggered. Document/history are untouched
        // by navigate_request on failure; the action's
        // own mutation commits below.
        // A queued page request suppresses the default
        // navigation (see NavigationRequest::from_report);
        // it is async and policy-pumped, so the action
        // itself reports NotTriggered, never Failed.
        let navigation_requested = report.requested_traversal.is_none()
            && report.requested_page_navigation.is_none()
            && (report.requested_navigation.is_some() || report.requested_form_post.is_some());
        if let Some(request) = NavigationRequest::from_report(&report) {
            if let Some(new_epoch) = self.navigate_request(stream, request).await {
                return Ok(ActionOutcome {
                    new_epoch,
                    new_layout_epoch: self.layout_epoch,
                    navigation: NavigationOutcome::Committed,
                    focused_node: None,
                });
            }
        }
        let (new_epoch, _) = self.relayout_and_commit();
        let focused_node = self
            .doc
            .nodes
            .iter()
            .find(|n| n.focused)
            .and_then(|n| n.agent_id);
        Ok(ActionOutcome {
            new_epoch,
            new_layout_epoch: self.layout_epoch,
            navigation: if navigation_requested {
                NavigationOutcome::Failed
            } else {
                NavigationOutcome::NotTriggered
            },
            focused_node,
        })
    }

    async fn execute_action(
        &mut self,
        stream: &mut TcpStream,
        expected: SnapshotEpochs,
        action: AgentAction,
    ) -> Result<ActionOutcome, ActionError> {
        if expected.dom != self.epoch {
            return Err(ActionError::StaleEpoch {
                expected: expected.dom,
                actual: self.epoch,
            });
        }
        // Defense-in-depth for ADR-0070: policy already
        // verified the pair, but the renderer re-checks
        // both halves at dispatch — a scroll/resize/reflow
        // since observation refuses even with an unchanged
        // DOM, before any action branch runs.
        if expected.layout != self.layout_epoch {
            return Err(ActionError::StaleLayoutEpoch {
                expected: expected.layout,
                actual: self.layout_epoch,
            });
        }

        if let AgentAction::ScrollBy { delta_x, delta_y } = action {
            // A non-finite delta must not poison the offset.
            let delta_x = if delta_x.is_finite() { delta_x } else { 0.0 };
            let delta_y = if delta_y.is_finite() { delta_y } else { 0.0 };
            self.scroll_offset.0 = (self.scroll_offset.0 + delta_x).max(0.0);
            self.scroll_offset.1 = (self.scroll_offset.1 + delta_y).max(0.0);
            let (new_epoch, _, _) = self.commit_layout(false);
            return Ok(ActionOutcome {
                new_epoch,
                new_layout_epoch: self.layout_epoch,
                navigation: NavigationOutcome::NotTriggered,
                focused_node: None,
            });
        }

        if let AgentAction::PressKey { key } = action {
            return self.execute_press_key(stream, key).await;
        }

        // ScrollContainer (PR5): move one overflow scroll
        // container, clamped to its content extent. The
        // target is resolved in the layout tree, not the
        // document, because plain containers carry a
        // synthetic agent id that `dom_css` never allocated.
        // Defense-in-depth mirrors ScrollToNode: password,
        // display-none, and hidden targets refuse here even
        // if policy was bypassed.
        if let AgentAction::ScrollContainer {
            node_id,
            delta_x,
            delta_y,
        } = action
        {
            if !delta_x.is_finite() || !delta_y.is_finite() {
                return Err(ActionError::NodeNotScrollable(node_id));
            }
            let target_box = self
                .layout_tree
                .boxes
                .iter()
                .find(|b| b.agent_id == Some(node_id))
                .ok_or(ActionError::NodeNotFound(node_id))?;
            if matches!(
                target_box.role,
                Some(SemanticRole::TextInput { is_password: true })
            ) {
                return Err(ActionError::SensitiveFieldBlocked(node_id));
            }
            let mut display_none_chain = target_box.style.display_none;
            let mut cursor = target_box.parent;
            while !display_none_chain {
                match cursor {
                    Some(parent_id) => {
                        let parent = self.layout_tree.get(parent_id);
                        display_none_chain = parent.style.display_none;
                        cursor = parent.parent;
                    }
                    None => break,
                }
            }
            if display_none_chain {
                return Err(ActionError::NodeNotFound(node_id));
            }
            if target_box.style.visibility_hidden
                || target_box.style.aria_hidden
                || target_box.style.effective_opacity < TaintFilterConfig::default().min_opacity
            {
                return Err(ActionError::NodeHidden(node_id));
            }
            if !target_box.is_scroll_container() {
                return Err(ActionError::NodeNotScrollable(node_id));
            }
            let current = target_box.clamped_scroll_offset();
            let max = target_box.max_scroll_offset;
            let next = (
                if target_box.overflow[0].is_scrollable() {
                    (current.0 + delta_x).clamp(0.0, max.0.max(0.0))
                } else {
                    0.0
                },
                if target_box.overflow[1].is_scrollable() {
                    (current.1 + delta_y).clamp(0.0, max.1.max(0.0))
                } else {
                    0.0
                },
            );
            self.container_scroll.insert(node_id, next);
            let (new_epoch, _, _) = self.commit_layout(false);
            return Ok(ActionOutcome {
                new_epoch,
                new_layout_epoch: self.layout_epoch,
                navigation: NavigationOutcome::NotTriggered,
                focused_node: None,
            });
        }

        // ScrollToNode (issue #47) / ScrollIntoView
        // (ADR-0083): scroll the target's layout box into
        // view (minimal nearest reveal, or the requested
        // block/inline alignment), WITHOUT dispatching a
        // focus event. A target with no layout box (e.g.
        // display:none) is NodeNotFound. Both actions
        // share every refusal below: password, display-none
        // chain, hidden; occlusion never blocks.
        let scroll_into_view = match &action {
            AgentAction::ScrollToNode { node_id } => {
                Some((*node_id, ScrollAlignment::Nearest, ScrollAlignment::Nearest))
            }
            AgentAction::ScrollIntoView {
                node_id,
                block,
                inline,
            } => Some((*node_id, *block, *inline)),
            _ => None,
        };
        if let Some((node_id, block, inline)) = scroll_into_view {
            let dom_id = self
                .doc
                .lookup_agent_node(node_id)
                .ok_or(ActionError::NodeNotFound(node_id))?;
            if matches!(
                self.doc.get(dom_id).role,
                Some(SemanticRole::TextInput { is_password: true })
            ) {
                return Err(ActionError::SensitiveFieldBlocked(node_id));
            }
            let target_box = self
                .layout_tree
                .boxes
                .iter()
                .find(|b| b.agent_id == Some(node_id))
                .ok_or(ActionError::NodeNotFound(node_id))?;
            // PR4: a display:none target (own or ancestor)
            // has no painted box to scroll to — the old
            // code found its zero/stale layout box and
            // scrolled to those coordinates anyway. Hidden
            // targets refuse as NodeHidden. Occlusion does
            // not block scrolling: making the node visible
            // is the point of the action.
            let mut display_none_chain = target_box.style.display_none;
            let mut cursor = target_box.parent;
            while !display_none_chain {
                match cursor {
                    Some(parent_id) => {
                        let parent = self.layout_tree.get(parent_id);
                        display_none_chain = parent.style.display_none;
                        cursor = parent.parent;
                    }
                    None => break,
                }
            }
            if display_none_chain {
                return Err(ActionError::NodeNotFound(node_id));
            }
            if target_box.style.visibility_hidden
                || target_box.style.aria_hidden
                || target_box.style.effective_opacity < TaintFilterConfig::default().min_opacity
            {
                return Err(ActionError::NodeHidden(node_id));
            }
            let border_box = target_box.border_box;
            if !border_box.x.is_finite()
                || !border_box.y.is_finite()
                || !border_box.width.is_finite()
                || !border_box.height.is_finite()
            {
                return Err(ActionError::NodeNotFound(node_id));
            }
            // Fixed/top-layer boxes already live in viewport
            // space; scrolling the document cannot move them
            // into view and must not jump to their viewport
            // coordinates as if they were document space.
            if target_box.in_fixed_subtree {
                let (new_epoch, _, _) = self.commit_layout(false);
                return Ok(ActionOutcome {
                    new_epoch,
                    new_layout_epoch: self.layout_epoch,
                    navigation: NavigationOutcome::NotTriggered,
                    focused_node: None,
                });
            }
            // Reveal through scroll containers first
            // (innermost-first), then the document, at the
            // requested alignment (ADR-0073/0083).
            self.reveal_box_aligned(target_box.id, block, inline);
            let (new_epoch, _, _) = self.commit_layout(false);
            return Ok(ActionOutcome {
                new_epoch,
                new_layout_epoch: self.layout_epoch,
                navigation: NavigationOutcome::NotTriggered,
                focused_node: None,
            });
        }

        let target_id = match &action {
            AgentAction::Click { node_id, .. }
            | AgentAction::TypeText { node_id, .. }
            | AgentAction::SelectOption { node_id, .. }
            | AgentAction::Focus { node_id } => *node_id,
            AgentAction::ScrollBy { .. }
            | AgentAction::PressKey { .. }
            | AgentAction::ScrollToNode { .. }
            | AgentAction::ScrollIntoView { .. }
            | AgentAction::ScrollContainer { .. } => unreachable!(),
        };

        if let AgentAction::Click { button, .. } = &action {
            if *button != MouseButton::Left {
                return Err(ActionError::UnsupportedMouseButton(target_id));
            }
        }
        let select_option = match &action {
            AgentAction::SelectOption { option_value, .. } => Some(option_value.clone()),
            _ => None,
        };
        // Defense-in-depth precondition check inside
        // tab_renderer (password, actionability, typing
        // role/readonly, select option); re-run after
        // handler stages below (Dot #89 P2-01).
        let mut dom_id = self.validate_action_target(
            target_id,
            matches!(action, AgentAction::Click { .. }),
            matches!(action, AgentAction::TypeText { .. }),
            select_option.as_deref(),
            true,
            false,
        )?;

        // Dispatch order (ADR-0073), after every refusal
        // above has been decided at the observed epoch:
        // blur(old) -> focus(target) -> click/input ->
        // change (typing/select) -> submit (press_enter
        // or an unprevented submit-button click) ->
        // link navigation. A handler that mutates the DOM
        // cannot undo a refusal already decided.
        let press_enter = matches!(
            &action,
            AgentAction::TypeText {
                press_enter: true,
                ..
            }
        );
        let is_click = matches!(action, AgentAction::Click { .. });
        let fires_change = matches!(
            action,
            AgentAction::TypeText { .. } | AgentAction::SelectOption { .. }
        );
        let is_type = matches!(action, AgentAction::TypeText { .. });
        // Submit-handler recheck baseline (ADR-0085):
        // the enclosing form identity policy evaluated,
        // captured before any handler stage runs. A
        // click-submit or TypeText+Enter whose handlers
        // rewrite it must not send under the approval.
        let observed_form = if is_click || press_enter {
            self.activation_identity(dom_id).form
        } else {
            None
        };
        // Link-recheck baseline (ADR-0086): the exact
        // link-activation destination policy evaluated
        // for the click target (nearest ancestor-or-self
        // `<a href>`), captured before the blur/focus
        // transition so no handler stage — blur, focus,
        // click, input, change, submit — can rewrite
        // the href under the approval. `None` means no
        // link destination was evaluated; a handler
        // creating one refuses below.
        let observed_link = if is_click {
            link_activation_href(&self.doc, dom_id)
        } else {
            None
        };
        let mut typed_value: Option<String> = None;
        // Focus transition first; if a blur/focus handler
        // mutated the DOM, revalidate every precondition
        // before the main event (Dot #89 P2-01) and only
        // then compute the synthetic event/value from the
        // post-handler document.
        // Lifecycle error paths commit too (Dot #89 loop
        // 2 P2-01): a blur handler may have mutated the
        // DOM before the focus dispatch fails (e.g. it
        // removed the target), and the published epoch
        // must never lag the document.
        let epoch_before_focus = self.epoch;
        let mut report = match self.dispatch_focus_transition(
            target_id,
            FocusValidation {
                is_click,
                is_type,
                select_option: select_option.as_deref(),
                allow_password: false,
            },
        ) {
            Ok(report) => report,
            Err(err) => {
                if self.epoch == epoch_before_focus {
                    self.relayout_and_commit();
                }
                return Err(err);
            }
        };
        if report.dom_mutated {
            dom_id = self.revalidate_after_handler(
                target_id,
                is_click,
                is_type,
                select_option.as_deref(),
                true,
                false,
            )?;
        }
        let submit_control = is_click && self.is_submit_control(dom_id);

        let synthetic = match action {
            AgentAction::Click { node_id, .. } => Some(SyntheticEvent::Click { target: node_id }),
            AgentAction::TypeText {
                node_id,
                text,
                clear_first,
                ..
            } => {
                // clear_first replaces the field; otherwise
                // append to the existing value (a textarea's
                // initial value is its text content).
                let next_value = if clear_first {
                    text
                } else {
                    let existing = self.doc.get(dom_id).value.clone().unwrap_or_else(|| {
                        if matches!(self.doc.get(dom_id).role, Some(SemanticRole::TextArea)) {
                            self.doc.inner_text(dom_id)
                        } else {
                            String::new()
                        }
                    });
                    format!("{existing}{text}")
                };
                typed_value = Some(next_value.clone());
                Some(SyntheticEvent::Input {
                    target: node_id,
                    new_value: next_value,
                })
            }
            AgentAction::SelectOption {
                node_id,
                option_value,
            } => Some(SyntheticEvent::Input {
                target: node_id,
                new_value: option_value,
            }),
            // The focus transition below is the action.
            AgentAction::Focus { .. } => None,
            AgentAction::ScrollBy { .. }
            | AgentAction::PressKey { .. }
            | AgentAction::ScrollToNode { .. }
            | AgentAction::ScrollIntoView { .. }
            | AgentAction::ScrollContainer { .. } => unreachable!(),
        };

        // #109: a value-addressed SelectOption selects the
        // first enabled option with that value (identity),
        // so duplicate values paint a deterministic label.
        if let Some(option_value) = select_option.as_deref() {
            self.doc.select_option_by_value(dom_id, option_value);
        }
        let checked_before = self.doc.get(dom_id).checked;
        let mut main_default_prevented = false;
        if let Some(synthetic) = synthetic {
            // Same lifecycle rule: blur/focus handlers may
            // already have mutated before this dispatch
            // fails, so commit before returning the error.
            let main_report = match self.js.dispatch_synthetic_event(&mut self.doc, synthetic) {
                Ok(report) => report,
                Err(_) => {
                    self.relayout_and_commit();
                    return Err(ActionError::NodeNotFound(target_id));
                }
            };
            main_default_prevented = main_report.default_prevented;
            Self::merge_report(&mut report, main_report);
        }
        // Checkbox/radio toggle fires input+change after
        // click (ADR-0081), only on a real checked change
        // the click handler did not prevent.
        if is_click
            && !main_default_prevented
            && checked_before.is_some()
            && self.doc.get(dom_id).checked != checked_before
        {
            for event in ["input", "change"] {
                if let Ok(r) = self.js.dispatch_synthetic_event(
                    &mut self.doc,
                    SyntheticEvent::Notify {
                        target: target_id,
                        event,
                    },
                ) {
                    Self::merge_report(&mut report, r);
                }
            }
        }
        if fires_change {
            if report.dom_mutated {
                let _ = self.revalidate_after_handler(
                    target_id,
                    is_click,
                    is_type,
                    select_option.as_deref(),
                    false,
                    false,
                )?;
            }
            if let Ok(change_report) = self.js.dispatch_synthetic_event(
                &mut self.doc,
                SyntheticEvent::Change { target: target_id },
            ) {
                Self::merge_report(&mut report, change_report);
            }
        }
        // Submit as the default action: press_enter after
        // typing, or clicking a submit button whose click
        // was not prevented. A submit that reports a
        // navigation takes over the navigation block below.
        let mut submit_dispatched = false;
        // Provenance of a GET navigation from the submit
        // dispatch (form submission, ADR-0085 recheck)
        // versus the click dispatch (link destination,
        // ADR-0086 recheck below): a submit that reports
        // a destination overwrites the link's in the
        // merged report, and a prevented/unsupported
        // submit leaves the link destination standing.
        let mut submit_navigation: Option<String> = None;
        if press_enter || (submit_control && !main_default_prevented) {
            submit_dispatched = true;
            if report.dom_mutated {
                dom_id = self.revalidate_after_handler(
                    target_id,
                    is_click,
                    is_type,
                    select_option.as_deref(),
                    false,
                    false,
                )?;
                // A handler may have retyped the control;
                // the submit default action only runs for
                // a still-submit control / typed field.
                if is_click && !self.is_submit_control(dom_id) {
                    self.relayout_and_commit();
                    return Err(ActionError::NodeNotInteractive(target_id));
                }
            }
            if let Ok(submit_report) = self.js.dispatch_synthetic_event(
                &mut self.doc,
                SyntheticEvent::Submit { target: target_id },
            ) {
                submit_navigation = submit_report.requested_navigation.clone();
                Self::merge_report(&mut report, submit_report);
            }
        }
        // Submit-handler recheck (ADR-0085): a form
        // submission about to be sent must be the
        // exact form identity policy evaluated (plus
        // the intended typed value). Any handler-stage
        // rewrite — field, added password/forbidden
        // field, action/method/enctype — refuses
        // before sending; the mutation itself commits
        // so the published epoch never lags the DOM.
        if submit_dispatched
            && report.requested_traversal.is_none()
            && report.requested_page_navigation.is_none()
            && (report.requested_navigation.is_some() || report.requested_form_post.is_some())
        {
            let typed = typed_value.as_deref().map(|value| (dom_id.0, value));
            let unchanged = match (&observed_form, self.activation_identity(dom_id).form) {
                (Some(observed), Some(current)) => form_identity_matches(observed, &current, typed),
                // No form before or after: the reported
                // navigation is a link click (a submit
                // control outside any form), not a form
                // submission — nothing to recheck. A
                // form appearing or vanishing mid-action
                // refuses.
                (None, None) => report.requested_form_post.is_none(),
                _ => false,
            };
            if !unchanged {
                self.relayout_and_commit();
                return Err(ActionError::NodeNotInteractive(target_id));
            }
        }
        // Link handler-rewrite recheck (ADR-0086): a
        // GET navigation that did not come from the
        // submit dispatch is the click's link
        // destination and must be exactly the one
        // policy evaluated before any handler ran.
        // Any rewrite — same-origin, cross-origin,
        // blocked, `javascript:`/`data:`, or an href
        // a handler added where none was evaluated —
        // refuses before any fetch: no network request
        // to the new href, document URL and history
        // untouched, mutation committed so the epoch
        // advances and the stale approval cannot be
        // reused for the rewritten destination.
        if is_click
            && report.requested_traversal.is_none()
            && report.requested_page_navigation.is_none()
            && report.requested_form_post.is_none()
            && submit_navigation.is_none()
            && !link_destination_matches(&observed_link, report.requested_navigation.as_deref())
        {
            self.relayout_and_commit();
            return Err(ActionError::NodeNotInteractive(target_id));
        }
        // Link click / form submit: resolve the reported
        // destination against the current document URL and
        // navigate *before* returning, so the document,
        // DomEpoch and FramePresented all update to the
        // destination page and the outcome carries the
        // post-navigation epoch. `preventDefault` already
        // suppressed the report inside the dispatch, so a
        // prevented click never reaches here. The focused
        // node of the old document is meaningless after
        // navigation: report `None`, never the stale id.
        // ADR-0089: a requested navigation that does
        // not commit is Failed below, never a silent
        // NotTriggered success on the old document.
        // A queued page request suppresses the default
        // navigation (see NavigationRequest::from_report);
        // it is async and policy-pumped, so the action
        // itself reports NotTriggered, never Failed.
        let navigation_requested = report.requested_traversal.is_none()
            && report.requested_page_navigation.is_none()
            && (report.requested_navigation.is_some() || report.requested_form_post.is_some());
        if let Some(request) = NavigationRequest::from_report(&report) {
            if let Some(new_epoch) = self.navigate_request(stream, request).await {
                return Ok(ActionOutcome {
                    new_epoch,
                    new_layout_epoch: self.layout_epoch,
                    navigation: NavigationOutcome::Committed,
                    focused_node: None,
                });
            }
        }

        // Exactly one DomEpoch advance per action; scroll
        // document+container are preserved and clamped by
        // the commit. If the mutation pushed the focused
        // target out of view, scroll minimally to reveal
        // it (a layout-only commit: DomEpoch does not move
        // again).
        let (new_epoch, _) = self.relayout_and_commit();
        let focused_node = self
            .doc
            .nodes
            .iter()
            .find(|n| n.focused)
            .and_then(|n| n.agent_id);
        if let Some(focused_id) = focused_node {
            if let Some(box_id) = self
                .layout_tree
                .boxes
                .iter()
                .find(|b| b.agent_id == Some(focused_id))
                .map(|b| b.id)
            {
                if !self.box_fully_visible(box_id) {
                    self.reveal_box(box_id);
                    self.commit_layout(false);
                }
            }
        }
        Ok(ActionOutcome {
            new_epoch,
            new_layout_epoch: self.layout_epoch,
            navigation: if navigation_requested {
                NavigationOutcome::Failed
            } else {
                NavigationOutcome::NotTriggered
            },
            focused_node,
        })
    }
}

/// Synchronous entry: the OS sandbox (ADR-0096) must be applied
/// before the Tokio runtime spawns worker threads, because Landlock
/// restricts the calling thread and is inherited only by threads
/// created afterwards. Fail-closed in every shipped mode: no
/// sandbox, no launch. Only the non-shipped ADR-0123 test-only
/// build may launch on non-Linux for a loopback fixture inside
/// a disposable isolated environment, recorded in the log.
fn main() -> Result<(), Box<dyn std::error::Error>> {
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

    let report = sandbox::require_and_apply(&shm_dir, &ipc_addr)
        .map_err(|err| format!("renderer sandbox refused launch: {err}"))?;

    tracing_subscriber::fmt::init();
    tracing::info!(
        tab_id = tab_id.0,
        %ipc_addr,
        sandbox_mode = report.mode,
        landlock_abi = report.landlock_abi,
        euid = report.euid,
        bounding_set_dropped = report.bounding_set_dropped,
        connect_ports = ?report.connect_ports,
        "tab_renderer starting"
    );
    if report.mode == sandbox::MODE_ISOLATED_TEST_ONLY_NO_OS_SANDBOX {
        // ADR-0123: never let this test-only run be mistaken
        // for sandboxed confinement evidence.
        tracing::warn!(
            "isolated test-only proof: renderer launched WITHOUT OS sandbox (disposable isolated environment, loopback fixture only)"
        );
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(ipc_addr, tab_id, shm_dir))
}

async fn run(
    ipc_addr: String,
    tab_id: TabId,
    shm_dir: PathBuf,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut stream = TcpStream::connect(&ipc_addr).await?;
    // Offline-corpus guard: when the operator names an
    // allowed fixture origin, outbound fetches are
    // restricted to it. An invalid value fails startup —
    // never a silent fall back to unrestricted fetching.
    // No unrestricted network fallback (Dot #165 loop2 P1): the
    // owner must declare either a single allowed origin
    // (GUI/headless/corpus) or explicit fixture connect ports
    // (Tier3 tests). Anything else refuses launch.
    let mut state = match env::var("AI_BROWSER_ALLOWED_ORIGIN") {
        Ok(origin) if !origin.is_empty() => RendererState::new_restricted(tab_id, shm_dir, &origin)
            .map_err(|err| format!("AI_BROWSER_ALLOWED_ORIGIN refused: {err}"))?,
        _ if env::var(sandbox::ENV_CONNECT_PORTS)
            .map(|value| !value.is_empty())
            .unwrap_or(false) =>
        {
            RendererState::new(tab_id, shm_dir)
        }
        _ => return Err("no owner-declared network profile; refusing unrestricted launch".into()),
    };

    // Replay guard (ADR-0097): shell request ids are issued
    // monotonically on this connection (AtomicU64 fetch_add in
    // the tab client). A request naming an id at or below the
    // highest already admitted is a duplicate/replay and is
    // dropped without acting — epoch checks remain the second
    // line for actions that carry an expected epoch.
    let mut highest_request_id: u64 = 0;
    loop {
        let env: IpcEnvelope<ShellToRenderer> =
            match read_frame_with_deadline(&mut stream, FRAME_COMPLETION_DEADLINE).await {
                Ok(msg) => msg,
                Err(err) => {
                    tracing::info!("IPC channel closed: {err}");
                    break;
                }
            };

        // Admission before acting (ADR-0097): tab binding +
        // structural resource limits, fail-closed. A limit
        // violation means the peer is not speaking the
        // contract; the channel closes rather than guessing
        // which later frames might be safe.
        if let Err(err) = validate_shell_envelope(&env, tab_id) {
            tracing::info!("IPC envelope refused: {err}");
            break;
        }
        if let Some(id) = env.request_id {
            if id.0 <= highest_request_id {
                tracing::info!("IPC replayed request id {} dropped", id.0);
                continue;
            }
            highest_request_id = id.0;
        }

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
                // Resize is layout/paint only: the DOM did
                // not mutate, but every observed action
                // snapshot is stale (ADR-0070).
                state.commit_layout(false);
                state.push_layout_epoch_advanced(&mut stream).await;
            }
            ShellToRenderer::Navigate { url, gate } => {
                state.navigation_gate = gate;
                // ADR-0082: a failed fetch answers the
                // RPC explicitly (NavigationFailed)
                // instead of leaving the caller hanging
                // until its timeout. The document and
                // history are untouched on failure
                // (navigate_to commits only after a
                // successful fetch).
                if state
                    .navigate_to(&mut stream, &url, None, req_id, HistoryMode::Push)
                    .await
                    .is_none()
                {
                    if let Some(req_id) = req_id {
                        let _ = state
                            .write_reply(
                                &mut stream,
                                IpcEnvelope {
                                    tab_id,
                                    request_id: Some(req_id),
                                    payload: RendererToShell::NavigationFailed,
                                },
                            )
                            .await;
                    }
                }
            }
            ShellToRenderer::PageNavigate {
                url,
                kind: _,
                expected_navigation,
                expected_epoch,
                expected_layout_epoch,
                gate,
            } => {
                let valid = expected_navigation == state.navigation_id
                    && expected_epoch == state.epoch
                    && expected_layout_epoch == state.layout_epoch
                    && url::Url::parse(&state.doc.url)
                        .is_ok_and(|base| matches!(base.scheme(), "http" | "https"))
                    && url.len() <= js_runtime::MAX_HISTORY_URL_BYTES
                    && url::Url::parse(&url)
                        .is_ok_and(|target| valid_page_navigation_target(&target));
                if valid {
                    state.navigation_gate = gate;
                }
                if !valid
                    || state
                        .navigate_request_with_reply(
                            &mut stream,
                            NavigationRequest::Get(url),
                            req_id,
                        )
                        .await
                        .is_none()
                {
                    state
                        .send_navigation_failed_reply(&mut stream, req_id)
                        .await;
                }
            }
            ShellToRenderer::PeekHistory { direction } => {
                // ADR-0082/0088: reveal the exact traversal
                // target and whether it shares the live
                // document, without moving, bound to the
                // current navigation/epoch pair, so the
                // shell can policy-gate it (identically
                // either way) before any GoBack/GoForward.
                let entry = match direction {
                    HistoryDirection::Back => state.nav_history.peek_back_entry().cloned(),
                    HistoryDirection::Forward => state.nav_history.peek_forward_entry().cloned(),
                };
                let same_document = entry
                    .as_ref()
                    .is_some_and(|e| state.entry_is_same_document(e));
                let url = entry.map(|e| e.url);
                let _ = state
                    .write_reply(
                        &mut stream,
                        IpcEnvelope {
                            tab_id,
                            request_id: req_id,
                            payload: RendererToShell::HistoryTarget {
                                direction,
                                url,
                                same_document,
                                navigation_id: state.navigation_id,
                                epoch: state.epoch,
                                layout_epoch: state.layout_epoch,
                            },
                        },
                    )
                    .await;
            }
            ShellToRenderer::GetSemanticTree {
                viewport_only,
                max_nodes,
            } => {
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
                // Readonly ids ride beside the snapshot
                // (ADR-0073), in document order, so policy
                // can hard-deny typing before IPC.
                let readonly_nodes = state.readonly_node_ids();
                let form_actions = state.form_actions();
                let form_post_bodies = state.form_post_bodies();
                let form_post_field_lens = state.form_post_field_lens();
                let link_destinations = state.link_destinations();
                state
                    .write_reply(
                        &mut stream,
                        IpcEnvelope {
                            tab_id,
                            request_id: req_id,
                            payload: RendererToShell::SemanticTree {
                                observed: ObservedSnapshot {
                                    snapshot: snap,
                                    layout_epoch: state.layout_epoch,
                                    content_valid: true,
                                    readonly_nodes,
                                    form_actions,
                                    form_post_bodies,
                                    form_post_field_lens,
                                    link_destinations,
                                },
                                navigation_id: state.navigation_id,
                            },
                        },
                    )
                    .await?;
            }
            ShellToRenderer::DiffSemanticTree {
                since,
                since_navigation,
            } => {
                let diff = state.history.diff_since_observed(since, since_navigation);
                state
                    .write_reply(
                        &mut stream,
                        IpcEnvelope {
                            tab_id,
                            request_id: req_id,
                            payload: RendererToShell::SemanticDiff {
                                diff,
                                destination: ipc_proto::types::SnapshotEpochs {
                                    dom: state.epoch,
                                    layout: state.layout_epoch,
                                },
                                destination_navigation: state.navigation_id,
                            },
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
                    state
                        .write_reply(
                            &mut stream,
                            IpcEnvelope {
                                tab_id,
                                request_id: req_id,
                                payload: RendererToShell::ViewportCaptured {
                                    frame,
                                    epoch: state.epoch,
                                    layout_epoch: state.layout_epoch,
                                    som_boxes,
                                },
                            },
                        )
                        .await?;
                }
            }
            ShellToRenderer::CaptureFramePng {
                expected_epoch,
                expected_layout_epoch,
                viewport_width,
                viewport_height,
                scale,
            } => {
                let result = state.capture_frame_png(
                    SnapshotEpochs {
                        dom: expected_epoch,
                        layout: expected_layout_epoch,
                    },
                    viewport_width,
                    viewport_height,
                    scale,
                );
                state
                    .write_reply(
                        &mut stream,
                        IpcEnvelope {
                            tab_id,
                            request_id: req_id,
                            payload: RendererToShell::FramePngCapture(result),
                        },
                    )
                    .await?;
            }
            ShellToRenderer::WaitForNetworkIdle {
                quiet_window_ms,
                timeout_ms,
            } => {
                let (timed_out, in_flight_requests) =
                    state.net.wait_for_idle(quiet_window_ms, timeout_ms).await;
                state
                    .write_reply(
                        &mut stream,
                        IpcEnvelope {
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
            ShellToRenderer::PerformAction {
                expected_epoch,
                expected_layout_epoch,
                action,
                gate,
            } => {
                state.navigation_gate = gate;
                let result = state
                    .execute_action(
                        &mut stream,
                        SnapshotEpochs {
                            dom: expected_epoch,
                            layout: expected_layout_epoch,
                        },
                        action,
                    )
                    .await;
                let outcome = result.as_ref().ok().map(|o| (o.new_epoch, o.navigation));
                state
                    .write_reply(
                        &mut stream,
                        IpcEnvelope {
                            tab_id,
                            request_id: req_id,
                            payload: RendererToShell::ActionResult(result),
                        },
                    )
                    .await?;
                if let Some((new_epoch, navigation)) = outcome {
                    // Scroll actions advance only the layout
                    // epoch; everything else also mutated
                    // (or may have mutated) the DOM.
                    if new_epoch != expected_epoch {
                        state.push_epoch_advanced(&mut stream).await;
                    } else {
                        state.push_layout_epoch_advanced(&mut stream).await;
                    }
                    // Non-navigating actions (scroll, type, click, ...)
                    // relayout but previously presented no frame, so
                    // the desktop kept stale pixels (#58). Navigation
                    // already presented its frame inside navigate_to;
                    // presenting again would duplicate it.
                    if navigation != NavigationOutcome::Committed {
                        state.push_frame_presented(&mut stream).await;
                    }
                }
            }
            ShellToRenderer::HumanPointerClick { x, y, button } => {
                // Same rule as agent clicks (issue #61): a human
                // right/middle click must not run primary handlers.
                if button != MouseButton::Left {
                    continue;
                }
                // Human Take Over click: hit-test the paint list at the
                // pointer position; the topmost box wins, as in a real
                // browser — an overlay swallows the click, and a
                // span/text inside a button resolves to the button.
                // A disabled control does not fire. Dispatch,
                // handler-stage revalidation, and epoch commits live
                // in `human_pointer_click` (Dot #89 loop 2).
                let paint_list =
                    build_paint_list(&state.layout_tree, state.viewport, state.scroll_offset);
                if let Some(hit) = hit_test_topmost(&paint_list, x, y) {
                    let resolved = interactive_ancestor(&state.layout_tree, hit.box_id)
                        .filter(|b| !b.disabled)
                        .and_then(|b| b.agent_id);
                    if let Some(target) = resolved {
                        match state.human_pointer_click(target) {
                            HumanOutcome::Committed => {
                                state.push_epoch_advanced(&mut stream).await;
                                state.push_frame_presented(&mut stream).await;
                            }
                            HumanOutcome::Navigation(request) => {
                                let navigated =
                                    state.navigate_request(&mut stream, request).await.is_some();
                                if !navigated {
                                    state.relayout_and_commit();
                                    state.push_epoch_advanced(&mut stream).await;
                                    state.push_frame_presented(&mut stream).await;
                                }
                            }
                            HumanOutcome::Nothing => {}
                        }
                    }
                }
            }
            ShellToRenderer::HumanScroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                // Take Over wheel (PR5): per-axis scroll
                // chaining from the container under the
                // pointer outward to the document (see
                // `apply_human_scroll`). Either way present
                // the new frame, or the visible page never
                // updates (PR #65 review P2).
                state.apply_human_scroll(x, y, delta_x, delta_y);
                // Human scroll moves paint only: layout
                // epoch advances, DOM epoch does not, and
                // any agent action snapshot from before the
                // scroll is stale (ADR-0070).
                state.commit_layout(false);
                state.push_layout_epoch_advanced(&mut stream).await;
                state.push_frame_presented(&mut stream).await;
            }
            ShellToRenderer::HumanKeyInput { key, modifiers: _ } => {
                // Human Take Over typing on the focused node:
                // role guard, readonly/disabled refusal, Enter
                // submit/newline, and epoch commits live in
                // `human_key_input` (Dot #89 loop 2). Human
                // typing is permitted on password fields.
                match state.human_key_input(&key) {
                    HumanOutcome::Committed => {
                        state.push_epoch_advanced(&mut stream).await;
                        state.push_frame_presented(&mut stream).await;
                    }
                    HumanOutcome::Navigation(request) => {
                        let navigated =
                            state.navigate_request(&mut stream, request).await.is_some();
                        if !navigated {
                            state.relayout_and_commit();
                            state.push_epoch_advanced(&mut stream).await;
                            state.push_frame_presented(&mut stream).await;
                        }
                    }
                    HumanOutcome::Nothing => {}
                }
            }
            ShellToRenderer::GoBack {
                expected_target,
                expected_same_document,
                gate,
            } => {
                state.navigation_gate = gate;
                state
                    .traverse_history(
                        &mut stream,
                        HistoryDirection::Back,
                        expected_target,
                        expected_same_document,
                        req_id,
                    )
                    .await;
            }
            ShellToRenderer::GoForward {
                expected_target,
                expected_same_document,
                gate,
            } => {
                state.navigation_gate = gate;
                state
                    .traverse_history(
                        &mut stream,
                        HistoryDirection::Forward,
                        expected_target,
                        expected_same_document,
                        req_id,
                    )
                    .await;
            }
            ShellToRenderer::Reload {
                bypass_cache: _,
                expected_url,
                expected_navigation,
                gate,
            } => {
                state.navigation_gate = gate;
                // Re-fetch the displayed document without pushing a
                // new history entry (Traverse): the JS context is
                // reset and inline scripts re-run inside
                // navigate_to. A non-HTTP document (about:blank)
                // has nothing to re-fetch, so answer immediately
                // with the current document instead of hanging the
                // RPC caller. The renderer holds no cache, so
                // bypass_cache is ignored.
                // Dot #107 loop1 P1: fetch the exact URL policy
                // evaluated, bound to its navigation — never
                // `nav_history.current()`, which still names the
                // pre-redirect entry (A) when a Back traversal
                // landed on the redirect target (B) policy
                // approved. A navigation/URL mismatch since
                // evaluation refuses (answers current document).
                let bound =
                    state.navigation_id == expected_navigation && state.doc.url == expected_url;
                if bound && is_http_url(&expected_url) {
                    if state
                        .navigate_to(
                            &mut stream,
                            &expected_url,
                            None,
                            req_id,
                            HistoryMode::Traverse {
                                restore_scroll: state.scroll_offset,
                                state: state.nav_history.current_entry().state.clone(),
                                state_origin: state
                                    .nav_history
                                    .current_entry()
                                    .state_origin
                                    .clone(),
                                target_cursor: state.nav_history.cursor(),
                            },
                        )
                        .await
                        .is_none()
                    {
                        // Reload fetch failed: NavigationFailed,
                        // document + cursor preserved.
                        state
                            .send_navigation_failed_reply(&mut stream, req_id)
                            .await;
                    }
                } else {
                    state
                        .send_navigation_committed_reply(&mut stream, req_id)
                        .await;
                }
            }
            _ => {}
        }
        // Page-initiated traversal (ADR-0091): reply
        // sites already flushed the queued direction
        // BEFORE their reply (Dot #129 P2 ordering);
        // this drain is the fallback for arms with no
        // reply (human input), emitting after the
        // message's commit, bound to the navigation +
        // epoch pair it was queued in. The shell owner
        // pumps it through PeekHistory + policy; the
        // renderer never moves the cursor for page JS.
        state.flush_pending_page_request(&mut stream).await;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ipc_proto::framing::read_frame;
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::{oneshot, Notify};
    use tokio::task::JoinHandle;

    #[test]
    fn nav_history_push_back_forward_truncates_forward_branch() {
        let mut history = NavHistory::new();
        assert_eq!(history.current(), "about:blank");
        history.push("/a".to_string());
        history.push("/b".to_string());
        assert_eq!(history.current(), "/b");
        assert_eq!(history.go_back(), Some("/a"));
        assert_eq!(history.current(), "/a");
        // Navigating after going back drops the forward branch (/b).
        history.push("/c".to_string());
        assert_eq!(history.current(), "/c");
        assert_eq!(
            history.go_forward(),
            None,
            "forward branch must be truncated after a new push"
        );
        assert_eq!(history.go_back(), Some("/a"));
    }

    #[test]
    fn nav_history_bounds_return_none_without_panicking() {
        let mut history = NavHistory::new();
        assert_eq!(
            history.go_back(),
            None,
            "go_back at index 0 must return None"
        );
        assert_eq!(
            history.go_forward(),
            None,
            "go_forward at the end must return None"
        );
        history.push("/a".to_string());
        assert_eq!(
            history.go_forward(),
            None,
            "go_forward at the end after one push must return None"
        );
        assert_eq!(history.go_back(), Some("about:blank"));
        assert_eq!(
            history.go_back(),
            None,
            "go_back at index 0 after returning must return None again"
        );
    }

    #[test]
    fn nav_history_peek_does_not_move_cursor() {
        // Review 1/3 on PR #4: traversal peeks the target, fetches,
        // and only then moves the cursor — so peeking must be a pure
        // read, and the cursor must still be where the last committed
        // move (or push) left it.
        let mut history = NavHistory::new();
        assert_eq!(history.peek_back(), None, "no entry before the seed");
        assert_eq!(history.peek_forward(), None, "no entry after the seed");
        history.push("/a".to_string());
        history.push("/b".to_string());
        assert_eq!(history.peek_back(), Some("/a"));
        assert_eq!(
            history.current(),
            "/b",
            "peeking back must not move the cursor"
        );
        assert_eq!(history.peek_forward(), None, "at the end of history");
        assert_eq!(history.go_back(), Some("/a"));
        assert_eq!(history.peek_back(), Some("about:blank"));
        assert_eq!(history.peek_forward(), Some("/b"));
        assert_eq!(
            history.current(),
            "/a",
            "peeking after a move must not move again"
        );
        assert_eq!(history.go_back(), Some("about:blank"));
        assert_eq!(history.peek_back(), None, "back at the seed");
        assert_eq!(history.current(), "about:blank");
    }

    /// Renderer state over a local document, plus a dummy
    /// IPC stream pair: `execute_action` only writes to
    /// the stream on navigation, which these tests never
    /// trigger. No network, no fixed sleeps.
    async fn state_with_html(name: &str, html: &str) -> (RendererState, TcpStream, PathBuf) {
        let (stream, shm_dir) = renderer_test_io(name).await;
        let mut state = RendererState::new(TabId(1), shm_dir.clone());
        state.doc = Document::parse_simple_html("https://example.test/", html);
        state.relayout_and_commit();
        (state, stream, shm_dir)
    }

    async fn renderer_test_io(name: &str) -> (TcpStream, PathBuf) {
        let shm_dir = std::env::temp_dir().join(format!(
            "ai_browser_actionability_{name}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&shm_dir);
        std::fs::create_dir_all(&shm_dir).expect("create shm dir");
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("listener addr");
        let client = TcpStream::connect(addr).await.expect("connect loopback");
        let (stream, _) = listener.accept().await.expect("accept loopback");
        drop(client);
        (stream, shm_dir)
    }

    async fn navigation_http_fixture(
        mut slow_gate: Option<(oneshot::Sender<()>, Arc<Notify>)>,
    ) -> (String, oneshot::Sender<()>, JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind HTTP fixture");
        let origin = format!("http://{}", listener.local_addr().expect("fixture addr"));
        let (shutdown, stopped) = oneshot::channel();
        let server = tokio::spawn(async move {
            let mut paths = Vec::new();
            let serve = async {
                let mut a_hits = 0;
                loop {
                    let (socket, _) = listener.accept().await.expect("accept HTTP request");
                    let mut socket = BufReader::new(socket);
                    let mut request = String::new();
                    loop {
                        let bytes = socket.read_line(&mut request).await.expect("read request");
                        assert_ne!(bytes, 0, "EOF before end of request headers");
                        if request.ends_with("\r\n\r\n") {
                            break;
                        }
                    }
                    let path = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_ascii_whitespace().nth(1))
                        .expect("request path");
                    paths.push(path.to_owned());
                    let title = match path {
                        "/drop" => continue, // Close without an HTTP response.
                        "/a" => {
                            a_hits += 1;
                            match a_hits {
                                1 => "A1",
                                2 => "A2",
                                3 => "A3",
                                _ => panic!("unexpected /a hit: {a_hits}"),
                            }
                        }
                        "/b" => "B",
                        "/slow" => {
                            let (received, release) = slow_gate.take().expect("one gated request");
                            let _ = received.send(());
                            release.notified().await;
                            "Slow"
                        }
                        _ => panic!("unexpected fixture path: {path}"),
                    };
                    let body = format!(
                        "<html><head><title>{title}</title></head><body>{title}</body></html>"
                    );
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{body}",
                        body.len()
                    );
                    // The cancelled client may already have closed its socket.
                    let _ = socket.get_mut().write_all(response.as_bytes()).await;
                }
            };
            // Dropping the sender also stops the server, even at the slow gate.
            tokio::select! {
                _ = stopped => {}
                _ = serve => {}
            }
            paths
        });
        (origin, shutdown, server)
    }

    #[tokio::test]
    async fn renderer_navigation_a_b_a_a_commits_in_order() {
        let (origin, shutdown, server) = navigation_http_fixture(None).await;
        let (mut stream, shm_dir) = renderer_test_io("navigation_a_b_a_a").await;
        let mut state = RendererState::new_restricted(TabId(1), shm_dir.clone(), &origin)
            .expect("restricted renderer");
        let a = format!("{origin}/a");
        let b = format!("{origin}/b");
        let mut navigation_id = state.navigation_id;
        let mut epoch = state.epoch;

        // Every commit installs a fresh generation (ADR-0075), even
        // when /a is already current on the final leg.
        for (url, title) in [(&a, "A1"), (&b, "B"), (&a, "A2"), (&a, "A3")] {
            let committed = state
                .navigate_to(&mut stream, url, None, None, HistoryMode::Push)
                .await
                .expect("navigation commits");
            assert_eq!(&state.doc.url, url);
            assert_eq!(state.doc.title, title);
            assert_eq!(state.navigation_id.0, navigation_id.0 + 1);
            assert_eq!(committed.0, epoch.0 + 1);
            assert_eq!(state.epoch, committed);
            navigation_id = state.navigation_id;
            epoch = state.epoch;
        }

        // All three /a visits are separate session-history entries (ADR-0082).
        let entries: Vec<_> = state
            .nav_history
            .entries
            .iter()
            .map(|entry| entry.url.as_str())
            .collect();
        assert_eq!(
            entries,
            [
                "about:blank",
                a.as_str(),
                b.as_str(),
                a.as_str(),
                a.as_str()
            ]
        );
        assert_eq!(state.nav_history.cursor(), 4);

        let _ = shutdown.send(());
        assert_eq!(
            server.await.expect("HTTP fixture task"),
            ["/a", "/b", "/a", "/a"]
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_failed_navigation_keeps_page_and_history() {
        let (origin, shutdown, server) = navigation_http_fixture(None).await;
        let (mut stream, shm_dir) = renderer_test_io("failed_navigation").await;
        let mut state = RendererState::new_restricted(TabId(1), shm_dir.clone(), &origin)
            .expect("restricted renderer");
        let a = format!("{origin}/a");
        let dropped = format!("{origin}/drop");
        let b = format!("{origin}/b");

        let epoch = state
            .navigate_to(&mut stream, &a, None, None, HistoryMode::Push)
            .await
            .expect("initial navigation commits");
        assert_eq!(state.doc.url, a);
        assert_eq!(state.doc.title, "A1");
        assert_eq!(state.epoch, epoch);
        let entries = state.nav_history.entries.clone();
        let cursor = state.nav_history.cursor();
        let navigation_id = state.navigation_id;

        let failed = state
            .navigate_to(&mut stream, &dropped, None, None, HistoryMode::Push)
            .await;
        assert_eq!(failed, None, "closing without a response must fail");
        assert_eq!(state.doc.url, a);
        assert_eq!(state.doc.title, "A1");
        assert_eq!(state.nav_history.entries, entries);
        assert_eq!(state.nav_history.cursor(), cursor);
        assert_eq!(state.navigation_id, navigation_id);
        assert_eq!(state.epoch, epoch);
        assert_eq!(state.net.in_flight_count(), 0);

        let committed = state
            .navigate_to(&mut stream, &b, None, None, HistoryMode::Push)
            .await
            .expect("navigation after fetch failure commits");
        assert_eq!(state.doc.url, b);
        assert_eq!(state.doc.title, "B");
        assert_eq!(state.navigation_id.0, navigation_id.0 + 1);
        assert_eq!(committed.0, epoch.0 + 1);
        assert_eq!(state.epoch, committed);

        let _ = shutdown.send(());
        assert_eq!(
            server.await.expect("HTTP fixture task"),
            ["/a", "/drop", "/b"]
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_failed_mid_history_push_keeps_forward_branch() {
        let (origin, shutdown, server) = navigation_http_fixture(None).await;
        let (mut stream, shm_dir) = renderer_test_io("failed_mid_history_push").await;
        let mut state = RendererState::new_restricted(TabId(1), shm_dir.clone(), &origin)
            .expect("restricted renderer");
        let a = format!("{origin}/a");
        let b = format!("{origin}/b");
        let dropped = format!("{origin}/drop");

        for url in [&a, &b] {
            state
                .navigate_to(&mut stream, url, None, None, HistoryMode::Push)
                .await
                .expect("initial navigation commits");
        }
        assert_eq!(state.doc.url, b);
        assert_eq!(state.doc.title, "B");
        assert_eq!(state.nav_history.cursor(), 2);
        assert_eq!(state.nav_history.peek_forward(), None);

        // Cross-document Back re-fetches /a (title A2) and leaves /b as
        // the forward branch.
        state
            .traverse_history(
                &mut stream,
                HistoryDirection::Back,
                Some(a.clone()),
                false,
                None,
            )
            .await;
        assert_eq!(state.doc.url, a);
        assert_eq!(state.doc.title, "A2");
        assert_eq!(state.nav_history.cursor(), 1);
        assert_eq!(state.nav_history.peek_forward(), Some(b.as_str()));
        let entries = state.nav_history.entries.clone();
        let cursor = state.nav_history.cursor();
        let navigation_id = state.navigation_id;
        let epoch = state.epoch;

        // A failed Push from mid-history must not truncate the forward
        // branch or move the displayed page/cursor/generation.
        let failed = state
            .navigate_to(&mut stream, &dropped, None, None, HistoryMode::Push)
            .await;
        assert_eq!(failed, None, "closing without a response must fail");
        assert_eq!(state.doc.url, a);
        assert_eq!(state.doc.title, "A2");
        assert_eq!(state.nav_history.entries, entries);
        assert_eq!(state.nav_history.cursor(), cursor);
        assert_eq!(state.nav_history.peek_forward(), Some(b.as_str()));
        assert_eq!(state.navigation_id, navigation_id);
        assert_eq!(state.epoch, epoch);
        assert_eq!(state.net.in_flight_count(), 0);

        // Forward still replays the preserved /b entry.
        state
            .traverse_history(
                &mut stream,
                HistoryDirection::Forward,
                Some(b.clone()),
                false,
                None,
            )
            .await;
        assert_eq!(state.doc.url, b);
        assert_eq!(state.doc.title, "B");
        assert_eq!(state.nav_history.entries, entries);
        assert_eq!(state.nav_history.cursor(), 2);
        assert_eq!(state.nav_history.peek_forward(), None);
        assert_eq!(state.navigation_id.0, navigation_id.0 + 1);
        assert_eq!(state.epoch.0, epoch.0 + 1);

        // A successful Push from mid-history does truncate: Back to /a
        // (title A3), then Push /b replaces the old forward entry
        // instead of appending after it.
        state
            .traverse_history(
                &mut stream,
                HistoryDirection::Back,
                Some(a.clone()),
                false,
                None,
            )
            .await;
        assert_eq!(state.doc.title, "A3");
        assert_eq!(state.nav_history.cursor(), 1);
        state
            .navigate_to(&mut stream, &b, None, None, HistoryMode::Push)
            .await
            .expect("mid-history push commits");
        let entry_urls: Vec<_> = state
            .nav_history
            .entries
            .iter()
            .map(|entry| entry.url.as_str())
            .collect();
        assert_eq!(entry_urls, ["about:blank", a.as_str(), b.as_str()]);
        assert_eq!(state.nav_history.cursor(), 2);
        assert_eq!(state.nav_history.peek_forward(), None);
        assert_eq!(state.net.in_flight_count(), 0);

        let _ = shutdown.send(());
        assert_eq!(
            server.await.expect("HTTP fixture task"),
            ["/a", "/b", "/a", "/drop", "/b", "/a", "/b"]
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_cancelled_navigation_does_not_commit_late_response() {
        let (received, request_in_flight) = oneshot::channel();
        let release = Arc::new(Notify::new());
        let (origin, shutdown, server) =
            navigation_http_fixture(Some((received, Arc::clone(&release)))).await;
        let (mut stream, shm_dir) = renderer_test_io("cancelled_navigation").await;
        let mut state = RendererState::new_restricted(TabId(1), shm_dir.clone(), &origin)
            .expect("restricted renderer");
        let slow = format!("{origin}/slow");
        let b = format!("{origin}/b");
        let navigation_id = state.navigation_id;
        let epoch = state.epoch;

        {
            let mut pending = std::pin::pin!(state.navigate_to(
                &mut stream,
                &slow,
                None,
                None,
                HistoryMode::Push,
            ));
            // Poll navigation first: it must be pending when the fixture
            // confirms receipt, with no response possible before release.
            tokio::select! {
                biased;
                result = &mut pending => panic!("gated navigation completed: {result:?}"),
                received = request_in_flight => received.expect("fixture received /slow"),
            }
        }
        // Dropping the future drops the in-flight guard before the server responds.
        assert_eq!(state.net.in_flight_count(), 0);
        assert_eq!(state.doc.title, "New Tab");
        assert_eq!(state.doc.url, "about:blank");
        assert_eq!(state.nav_history.len(), 1);
        assert_eq!(state.nav_history.cursor(), 0);
        assert_eq!(state.navigation_id, navigation_id);
        assert_eq!(state.epoch, epoch);

        // The fixture attempts the late write before serving /b.
        release.notify_one();
        let committed = state
            .navigate_to(&mut stream, &b, None, None, HistoryMode::Push)
            .await
            .expect("navigation after cancellation commits");
        assert_eq!(state.doc.url, b);
        assert_eq!(state.doc.title, "B");
        assert_eq!(state.navigation_id.0, navigation_id.0 + 1);
        assert_eq!(committed.0, epoch.0 + 1);
        assert_eq!(state.epoch, committed);
        let entries: Vec<_> = state
            .nav_history
            .entries
            .iter()
            .map(|entry| entry.url.as_str())
            .collect();
        assert_eq!(entries, ["about:blank", b.as_str()]);
        assert_eq!(state.nav_history.cursor(), 1);
        // The network client's RAII guard drops with the cancelled fetch
        // future and with B's completed fetch, not on async socket cleanup.
        assert_eq!(state.net.in_flight_count(), 0);

        let _ = shutdown.send(());
        assert_eq!(server.await.expect("HTTP fixture task"), ["/slow", "/b"]);
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    fn agent_id_named(state: &RendererState, name: &str) -> AgentNodeId {
        state
            .layout_tree
            .boxes
            .iter()
            .find(|b| b.raw_name.contains(name) && b.agent_id.is_some() && b.interactive)
            .and_then(|b| b.agent_id)
            .expect("interactive agent id")
    }

    #[tokio::test]
    async fn renderer_click_occluded_by_overlay_returns_node_occluded() {
        // Defense-in-depth: even if policy were bypassed,
        // the renderer itself refuses a click whose target
        // sits under a plain opaque overlay div, and the
        // epoch does not advance.
        let (mut state, mut stream, shm_dir) = state_with_html(
            "click_occluded",
            "<div style=\"position:relative; width:400px; height:200px\">\
             <button style=\"width:200px; height:40px\">Pay</button>\
             <div style=\"position:absolute; left:0; top:0; width:400px; height:200px; \
             background-color:#111111\"></div></div>",
        )
        .await;
        let target = agent_id_named(&state, "Pay");
        let epoch = state.epoch;
        let result = state
            .execute_action(
                &mut stream,
                SnapshotEpochs {
                    dom: epoch,
                    layout: state.layout_epoch,
                },
                AgentAction::Click {
                    node_id: target,
                    button: MouseButton::Left,
                },
            )
            .await;
        assert_eq!(
            result.unwrap_err(),
            ActionError::NodeOccluded {
                target,
                occluded_by: None,
            },
            "plain overlay div blocks the agent click in the renderer"
        );
        assert_eq!(state.epoch, epoch, "refused action must not advance epoch");
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_type_text_into_occluded_input_is_rejected() {
        // TypeText gets the same occlusion check as Click:
        // a transparent overlay over the input refuses the
        // typing and the field value stays untouched.
        let (mut state, mut stream, shm_dir) = state_with_html(
            "type_occluded",
            "<div style=\"position:relative; width:400px; height:200px\">\
             <input type=\"text\" placeholder=\"Name\" style=\"width:200px; height:40px\">\
             <div style=\"position:absolute; left:0; top:0; width:400px; height:200px\"></div></div>",
        )
        .await;
        let target = agent_id_named(&state, "Name");
        let epoch = state.epoch;
        let result = state
            .execute_action(
                &mut stream,
                SnapshotEpochs {
                    dom: epoch,
                    layout: state.layout_epoch,
                },
                AgentAction::TypeText {
                    node_id: target,
                    text: "Rizky".to_string(),
                    clear_first: true,
                    press_enter: false,
                },
            )
            .await;
        assert_eq!(
            result.unwrap_err(),
            ActionError::NodeOccluded {
                target,
                occluded_by: None,
            }
        );
        let dom_id = state.doc.lookup_agent_node(target).expect("input node");
        assert!(
            state
                .doc
                .get(dom_id)
                .value
                .as_deref()
                .unwrap_or("")
                .is_empty(),
            "occluded typing must not mutate the field"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_action_after_epoch_advance_returns_stale_epoch() {
        let (mut state, mut stream, shm_dir) = state_with_html(
            "stale_epoch",
            "<button style=\"width:200px; height:40px\">Pay</button>",
        )
        .await;
        let target = agent_id_named(&state, "Pay");
        let stale = DomEpoch(state.epoch.0 - 1);
        let result = state
            .execute_action(
                &mut stream,
                SnapshotEpochs {
                    dom: stale,
                    layout: state.layout_epoch,
                },
                AgentAction::Click {
                    node_id: target,
                    button: MouseButton::Left,
                },
            )
            .await;
        assert_eq!(
            result.unwrap_err(),
            ActionError::StaleEpoch {
                expected: stale,
                actual: state.epoch,
            },
            "epoch changed since observation: abort fail-safe, no blind retry"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_click_visible_button_succeeds() {
        let (mut state, mut stream, shm_dir) = state_with_html(
            "click_visible",
            "<button style=\"width:200px; height:40px\">Pay</button>",
        )
        .await;
        let target = agent_id_named(&state, "Pay");
        let epoch = state.epoch;
        let result = state
            .execute_action(
                &mut stream,
                SnapshotEpochs {
                    dom: epoch,
                    layout: state.layout_epoch,
                },
                AgentAction::Click {
                    node_id: target,
                    button: MouseButton::Left,
                },
            )
            .await;
        assert!(result.is_ok(), "visible button click succeeds: {result:?}");
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    const SCROLLER_HTML: &str =
        "<div aria-label=\"Feed\" style=\"width:200px;height:50px;overflow:auto\">\
         <div style=\"height:100px\"></div>\
         <button style=\"width:100px;height:40px\">Pay</button></div>";

    fn container_id(state: &RendererState) -> AgentNodeId {
        state
            .layout_tree
            .boxes
            .iter()
            .find(|b| b.role == Some(SemanticRole::GenericInteractive))
            .and_then(|b| b.agent_id)
            .expect("scroll container synthetic id")
    }

    fn container_id_named(state: &RendererState, name: &str) -> AgentNodeId {
        state
            .layout_tree
            .boxes
            .iter()
            .find(|b| b.role == Some(SemanticRole::GenericInteractive) && b.raw_name.contains(name))
            .and_then(|b| b.agent_id)
            .expect("named scroll container synthetic id")
    }

    #[tokio::test]
    async fn human_wheel_diagonal_splits_axes_across_nested_scrollers() {
        // PR #84 review P2: a horizontal-only inner scroller
        // must not swallow the vertical half of a diagonal
        // trackpad scroll. Inner takes delta_x, the
        // vertical-only outer ancestor takes delta_y, and
        // the document does not move.
        let (mut state, _stream, shm_dir) = state_with_html(
            "wheel_diagonal",
            "<div aria-label=\"Outer\" style=\"width:200px;height:100px;\
             overflow-x:hidden;overflow-y:auto\">\
             <div aria-label=\"Inner\" style=\"width:200px;height:50px;\
             overflow-x:auto;overflow-y:hidden\">\
             <div style=\"width:400px;height:50px\"></div></div>\
             <div style=\"height:200px\"></div></div>",
        )
        .await;
        let inner = container_id_named(&state, "Inner");
        let outer = container_id_named(&state, "Outer");
        state.apply_human_scroll(10.0, 10.0, 30.0, 40.0);
        assert_eq!(
            state.container_scroll.get(&inner),
            Some(&(30.0, 0.0)),
            "inner scroller consumes only the horizontal delta"
        );
        assert_eq!(
            state.container_scroll.get(&outer),
            Some(&(0.0, 40.0)),
            "vertical remainder chains to the outer scroller"
        );
        assert_eq!(state.scroll_offset, (0.0, 0.0), "document does not scroll");
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn human_wheel_partial_consumption_at_edge_chains_remainder() {
        // PR #84 review P2: an inner scroller reaching its
        // edge mid-event consumes only up to the edge; the
        // remainder chains to the ancestor scroller, and
        // what that cannot take either scrolls the document.
        // Inner max = 140 - 50 = 90, outer max =
        // (50 + 200) - 100 = 150, so delta_y 400 splits
        // 90 / 150 / 160.
        let (mut state, _stream, shm_dir) = state_with_html(
            "wheel_partial_edge",
            "<div aria-label=\"Outer\" style=\"width:200px;height:100px;\
             overflow-x:hidden;overflow-y:auto\">\
             <div aria-label=\"Inner\" style=\"width:200px;height:50px;\
             overflow-x:hidden;overflow-y:auto\">\
             <div style=\"height:140px\"></div></div>\
             <div style=\"height:200px\"></div></div>",
        )
        .await;
        let inner = container_id_named(&state, "Inner");
        let outer = container_id_named(&state, "Outer");
        state.apply_human_scroll(10.0, 10.0, 0.0, 400.0);
        assert_eq!(
            state.container_scroll.get(&inner),
            Some(&(0.0, 90.0)),
            "inner scroller stops at its edge"
        );
        assert_eq!(
            state.container_scroll.get(&outer),
            Some(&(0.0, 150.0)),
            "ancestor takes the next slice, also to its edge"
        );
        assert_eq!(
            state.scroll_offset,
            (0.0, 160.0),
            "the rest scrolls the document; nothing is dropped"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_scroll_container_action_advances_layout_epoch_only() {
        let (mut state, mut stream, shm_dir) =
            state_with_html("scroll_container", SCROLLER_HTML).await;
        let container = container_id(&state);
        let epoch = state.epoch;
        let outcome = state
            .execute_action(
                &mut stream,
                SnapshotEpochs {
                    dom: epoch,
                    layout: state.layout_epoch,
                },
                AgentAction::ScrollContainer {
                    node_id: container,
                    delta_x: 0.0,
                    delta_y: 10_000.0,
                },
            )
            .await
            .expect("scroll container succeeds");
        assert_eq!(outcome.new_epoch, epoch, "scroll does not mutate the DOM");
        assert!(
            outcome.new_layout_epoch.0 > 1,
            "scroll advances the layout epoch"
        );
        // Clamped to content extent: 140 content - 50 box.
        assert_eq!(state.container_scroll.get(&container), Some(&(0.0, 90.0)));
        let snap = state.history.latest().expect("snapshot");
        let button = snap
            .nodes
            .iter()
            .find(|n| n.name.as_untrusted_str().contains("Pay"))
            .expect("button in snapshot after scroll");
        assert!(button.actionable, "scrolled-into-view button actionable");
        assert_eq!(button.bounds.y, 10.0);
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_scroll_container_non_scrollable_target_is_rejected() {
        let (mut state, mut stream, shm_dir) =
            state_with_html("scroll_non_scrollable", SCROLLER_HTML).await;
        let button = agent_id_named(&state, "Pay");
        let epoch = state.epoch;
        let result = state
            .execute_action(
                &mut stream,
                SnapshotEpochs {
                    dom: epoch,
                    layout: state.layout_epoch,
                },
                AgentAction::ScrollContainer {
                    node_id: button,
                    delta_x: 0.0,
                    delta_y: 100.0,
                },
            )
            .await;
        assert_eq!(result.unwrap_err(), ActionError::NodeNotScrollable(button));
        assert_eq!(state.epoch, epoch, "refused scroll must not advance epoch");
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_scroll_to_node_reveals_target_inside_scroll_container() {
        let (mut state, mut stream, shm_dir) =
            state_with_html("scroll_to_reveal", SCROLLER_HTML).await;
        let container = container_id(&state);
        let button = agent_id_named(&state, "Pay");
        let epoch = state.epoch;
        state
            .execute_action(
                &mut stream,
                SnapshotEpochs {
                    dom: epoch,
                    layout: state.layout_epoch,
                },
                AgentAction::ScrollToNode { node_id: button },
            )
            .await
            .expect("scroll to node succeeds");
        assert_eq!(
            state.container_scroll.get(&container),
            Some(&(0.0, 90.0)),
            "container scrolled minimally to reveal the button"
        );
        assert_eq!(state.scroll_offset, (0.0, 0.0), "document did not scroll");
        let snap = state.history.latest().expect("snapshot");
        let node = snap
            .nodes
            .iter()
            .find(|n| n.id == button)
            .expect("button in snapshot");
        assert!(node.actionable);
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_action_after_scroll_only_commit_returns_stale_layout_epoch() {
        // ADR-0070 core case: a scroll/resize/reflow commit
        // moves only the layout epoch. An action naming the
        // pre-scroll pair must refuse in the renderer even
        // though its DOM epoch still matches.
        let (mut state, mut stream, shm_dir) = state_with_html(
            "stale_layout_epoch",
            "<button style=\"width:200px; height:40px\">Pay</button>",
        )
        .await;
        let target = agent_id_named(&state, "Pay");
        let observed = state.epochs();
        state.commit_layout(false);
        assert_eq!(state.epoch, observed.dom, "DOM epoch unchanged by scroll");
        let result = state
            .execute_action(
                &mut stream,
                observed,
                AgentAction::Click {
                    node_id: target,
                    button: MouseButton::Left,
                },
            )
            .await;
        assert_eq!(
            result.unwrap_err(),
            ActionError::StaleLayoutEpoch {
                expected: observed.layout,
                actual: state.layout_epoch,
            },
            "scroll without DOM mutation invalidates the action snapshot"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_scroll_into_view_center_aligns_nested_containers_innermost_first() {
        // ADR-0083: block=center aligns inside the inner
        // container first (scroll 80: button content
        // y100..140 centered in the 80px clip), then the
        // outer container (scroll 50: y80..120 centered in
        // the 100px clip); the document cannot center it
        // in the 760px viewport without scrolling negative,
        // so it stays at 0. Focus never moves.
        let (mut state, mut stream, shm_dir) = state_with_html(
            "scroll_into_view_nested",
            "<div aria-label=\"Outer\" style=\"width:200px;height:100px;overflow:auto\">\
             <div style=\"height:60px\"></div>\
             <div aria-label=\"Inner\" style=\"width:200px;height:80px;overflow:auto\">\
             <div style=\"height:100px\"></div>\
             <button style=\"width:100px;height:40px\">Pay</button>\
             <div style=\"height:100px\"></div></div>\
             <div style=\"height:100px\"></div></div>",
        )
        .await;
        let inner = container_id_named(&state, "Inner");
        let outer = container_id_named(&state, "Outer");
        let button = agent_id_named(&state, "Pay");
        let outcome = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::ScrollIntoView {
                    node_id: button,
                    block: ScrollAlignment::Center,
                    inline: ScrollAlignment::Nearest,
                },
            )
            .await
            .expect("scroll_into_view center succeeds");
        assert_eq!(outcome.focused_node, None, "no focus change");
        assert_eq!(
            state.container_scroll.get(&inner),
            Some(&(0.0, 80.0)),
            "inner container centers the button"
        );
        assert_eq!(
            state.container_scroll.get(&outer),
            Some(&(0.0, 50.0)),
            "outer container then centers the button"
        );
        assert_eq!(state.scroll_offset, (0.0, 0.0), "document clamped at 0");
        let snap = state.history.latest().expect("snapshot");
        let node = snap
            .nodes
            .iter()
            .find(|n| n.id == button)
            .expect("button in snapshot");
        assert!(node.actionable, "centered button actionable");
        assert!(!node.focused, "button not focused");
        assert_eq!(node.bounds.y, 30.0, "button centered in outer clip");
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_scroll_into_view_end_aligns_document_and_inline_end_container() {
        // block=end: document scrolls so the button's end
        // edge meets the viewport end (1000+40-760=280).
        let (mut state, mut stream, shm_dir) = state_with_html(
            "scroll_into_view_end",
            "<div style=\"height:1000px\"></div>\
             <button style=\"width:200px;height:40px\">Pay</button>\
             <div style=\"height:400px\"></div>",
        )
        .await;
        let button = agent_id_named(&state, "Pay");
        state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::ScrollIntoView {
                    node_id: button,
                    block: ScrollAlignment::End,
                    inline: ScrollAlignment::Start,
                },
            )
            .await
            .expect("scroll_into_view end succeeds");
        assert_eq!(state.scroll_offset, (0.0, 280.0), "end-aligned document");
        let snap = state.history.latest().expect("snapshot");
        let node = snap
            .nodes
            .iter()
            .find(|n| n.id == button)
            .expect("button in snapshot");
        assert_eq!(node.bounds.y, 720.0, "button end at viewport end");
        assert!(node.actionable && !node.focused);
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);

        // inline=end inside a horizontal scroll container:
        // button x500..600 end-aligns in the 200px clip
        // (container scroll x = 600-200 = 400).
        let (mut state, mut stream, shm_dir) = state_with_html(
            "scroll_into_view_inline_end",
            "<div aria-label=\"Strip\" style=\"width:200px;height:50px;overflow:auto\">\
             <div style=\"width:700px;height:50px\">\
             <button style=\"width:100px;height:40px;margin-left:500px\">Pay</button>\
             </div></div>",
        )
        .await;
        let strip = container_id_named(&state, "Strip");
        let button = agent_id_named(&state, "Pay");
        state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::ScrollIntoView {
                    node_id: button,
                    block: ScrollAlignment::Nearest,
                    inline: ScrollAlignment::End,
                },
            )
            .await
            .expect("scroll_into_view inline end succeeds");
        assert_eq!(
            state.container_scroll.get(&strip),
            Some(&(400.0, 0.0)),
            "container end-aligns the button inline"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_scroll_into_view_refuses_password_hidden_and_fixed_noop() {
        // Defense-in-depth parity with ScrollToNode:
        // password and hidden targets refuse in the
        // renderer; a fixed target is a no-op success.
        let (mut state, mut stream, shm_dir) = state_with_html(
            "scroll_into_view_refusals",
            "<input type=\"password\" placeholder=\"Secret\" style=\"width:200px;height:40px\">\
             <button style=\"width:100px;height:40px;visibility:hidden\">Ghost</button>\
             <button style=\"width:100px;height:40px;position:fixed;top:700px;left:0px\">Pin</button>\
             <div style=\"height:2000px\"></div>",
        )
        .await;
        let password = agent_id_named(&state, "Secret");
        let result = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::ScrollIntoView {
                    node_id: password,
                    block: ScrollAlignment::Center,
                    inline: ScrollAlignment::Center,
                },
            )
            .await;
        assert_eq!(
            result.unwrap_err(),
            ActionError::SensitiveFieldBlocked(password)
        );
        let ghost = agent_id_named(&state, "Ghost");
        let result = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::ScrollIntoView {
                    node_id: ghost,
                    block: ScrollAlignment::Center,
                    inline: ScrollAlignment::Center,
                },
            )
            .await;
        assert_eq!(result.unwrap_err(), ActionError::NodeHidden(ghost));
        let pin = agent_id_named(&state, "Pin");
        state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::ScrollIntoView {
                    node_id: pin,
                    block: ScrollAlignment::Center,
                    inline: ScrollAlignment::Center,
                },
            )
            .await
            .expect("fixed target is a no-op success");
        assert_eq!(
            state.scroll_offset,
            (0.0, 0.0),
            "fixed target must not scroll the document"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_scroll_by_advances_layout_epoch_without_dom_epoch() {
        let (mut state, mut stream, shm_dir) = state_with_html(
            "scroll_by_epochs",
            "<div style=\"height:2000px\"></div><button style=\"width:200px; height:40px\">Pay</button>",
        )
        .await;
        let observed = state.epochs();
        let outcome = state
            .execute_action(
                &mut stream,
                observed,
                AgentAction::ScrollBy {
                    delta_x: 0.0,
                    delta_y: 300.0,
                },
            )
            .await
            .expect("scroll by succeeds");
        assert_eq!(outcome.new_epoch, observed.dom);
        assert_eq!(outcome.new_layout_epoch.0, observed.layout.0 + 1);
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_capture_provenance_region_follows_container_scroll() {
        // ADR-0072 integration: capture after scrolling a
        // container — the redacted region follows the
        // painted (clipped) position, not document space,
        // and provenance carries the epoch pair + origin.
        let (mut state, _stream, shm_dir) = state_with_html(
            "capture_provenance_scroll",
            "<div style=\"width:300px;height:100px;overflow:auto\">\
             <div style=\"height:80px\"></div>\
             <div style=\"width:200px;height:60px;color:#ffffff;\
             background-color:#ffffff\">Secret camo</div>\
             <div style=\"height:200px\"></div></div>",
        )
        .await;
        let scroller = state
            .layout_tree
            .boxes
            .iter()
            .find(|b| b.is_scroll_container())
            .and_then(|b| b.agent_id)
            .expect("scroller agent id");
        state.container_scroll.insert(scroller, (0.0, 100.0));
        state.commit_layout(false);
        let captured = state
            .capture_frame_png(state.epochs(), 800, 600, 1.0)
            .expect("capture");
        let provenance = &captured.provenance;
        assert_eq!(provenance.dom_epoch, state.epoch);
        assert_eq!(provenance.layout_paint_epoch, state.layout_epoch);
        assert_eq!(
            provenance.primary_origin.as_serialized(),
            Some("https://example.test")
        );
        assert!(provenance
            .taint_flags
            .contains(ipc_proto::types::TaintFlags::CAMOUFLAGED_TEXT_SUPPRESSED));
        assert_eq!(provenance.redacted_regions.len(), 1);
        let region = provenance.redacted_regions[0];
        assert_eq!((region.y, region.height), (0.0, 64.0), "{region:?}"); // 40px painted, 64px-row mask
        assert_eq!(provenance.validate(), Ok(()));
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_capture_region_cap_refuses_whole_capture() {
        // More separated tainted regions than the cap:
        // explicit CaptureError, never partial redaction.
        // Coarse 256x64 masks (loop 2) need 320x128
        // pitch to stay separated past the region cap.
        let mut html = String::from("<div style=\"display:flex;flex-wrap:wrap;width:3840px\">");
        for i in 0..(MAX_REDACTED_REGIONS + 1) {
            html.push_str(&format!(
                "<div style=\"width:50px;height:20px;margin:0 270px 108px 0;font-size:8px;\
                 color:#ffffff;background-color:#ffffff\">Secret {i}</div>"
            ));
        }
        html.push_str("</div>");
        let (state, _stream, shm_dir) = state_with_html("capture_region_cap", &html).await;
        let result = state.capture_frame_png(state.epochs(), 4096, 3000, 0.25);
        match result {
            Err(CaptureError::ProvenanceCapExceeded { regions, .. }) => {
                assert!(regions > MAX_REDACTED_REGIONS, "regions={regions}");
            }
            Err(other) => panic!("wrong capture error: {other:?}"),
            Ok(captured) => panic!(
                "over-cap regions must refuse the capture, got {} regions",
                captured.provenance.redacted_regions.len()
            ),
        }
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }
    #[tokio::test]
    async fn renderer_form_control_rejection_matrix() {
        // ADR-0073 matrix: button / input / textarea /
        // a[href] x disabled / hidden / clipped /
        // occluded — every cell refuses deterministically
        // in the renderer, epoch and focus unchanged.
        let controls: [(&str, &str, &str); 4] = [
            (
                "button",
                "<button style=\"width:160px;height:40px;{style}\" {extra}>Pay</button>",
                "Pay",
            ),
            (
                "input",
                "<input type=\"text\" placeholder=\"Name\" style=\"width:160px;height:40px;{style}\" {extra}>",
                "Name",
            ),
            (
                "textarea",
                "<textarea aria-label=\"Note\" style=\"width:160px;height:60px;{style}\" {extra}>hi</textarea>",
                "Note",
            ),
            (
                "link",
                "<a href=\"/next\" style=\"display:inline-block;width:160px;height:40px;{style}\" {extra}>Next</a>",
                "Next",
            ),
        ];
        for (control, template, name) in controls {
            for (case, html, expected) in [
                (
                    "disabled",
                    template.replace("{style}", "").replace("{extra}", "disabled"),
                    "disabled",
                ),
                (
                    "hidden",
                    template
                        .replace("{style}", "visibility:hidden;")
                        .replace("{extra}", ""),
                    "hidden",
                ),
                (
                    "clipped",
                    format!(
                        "<div style=\"position:relative;width:300px;height:50px;overflow:hidden\">{}</div>",
                        template
                            .replace("{style}", "position:absolute;left:0;top:80px;")
                            .replace("{extra}", "")
                    ),
                    "clipped",
                ),
                (
                    "occluded",
                    format!(
                        "<div style=\"position:relative;width:300px;height:120px\">{}\
                         <div style=\"position:absolute;left:0;top:0;width:300px;height:120px;background-color:#111111\"></div></div>",
                        template.replace("{style}", "").replace("{extra}", "")
                    ),
                    "occluded",
                ),
            ] {
                let (mut state, mut stream, shm_dir) =
                    state_with_html(&format!("matrix_{control}_{case}"), &html).await;
                let target = agent_id_named(&state, name);
                let epoch = state.epoch;
                let result = state
                    .execute_action(
                        &mut stream,
                        state.epochs(),
                        AgentAction::Click {
                            node_id: target,
                            button: MouseButton::Left,
                        },
                    )
                    .await;
                let err = result.expect_err("matrix cell must refuse");
                let matches_expected = match expected {
                    "disabled" => err == ActionError::NodeDisabled(target),
                    "hidden" => err == ActionError::NodeHidden(target),
                    "clipped" => err == ActionError::NodeClipped(target),
                    _ => matches!(err, ActionError::NodeOccluded { target: t, .. } if t == target),
                };
                assert!(
                    matches_expected,
                    "{control} x {case}: wrong refusal {err:?}"
                );
                assert_eq!(state.epoch, epoch, "{control} x {case}: epoch must not move");
                assert!(
                    !state.doc.nodes.iter().any(|n| n.focused),
                    "{control} x {case}: refused action must not focus"
                );
                drop(state);
                let _ = std::fs::remove_dir_all(&shm_dir);
            }
        }
    }

    #[tokio::test]
    async fn renderer_readonly_typing_refused_click_focus_and_fieldset_disabled() {
        let (mut state, mut stream, shm_dir) = state_with_html(
            "readonly_fieldset",
            "<input type=\"text\" placeholder=\"Locked\" value=\"fixed\" readonly>\
             <fieldset disabled><button>Inside</button></fieldset>",
        )
        .await;
        let input = agent_id_named(&state, "Locked");
        let epoch = state.epoch;
        let result = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::TypeText {
                    node_id: input,
                    text: "new".to_string(),
                    clear_first: true,
                    press_enter: false,
                },
            )
            .await;
        assert_eq!(result.unwrap_err(), ActionError::NodeReadOnly(input));
        assert_eq!(
            state.epoch, epoch,
            "readonly refusal must not advance epoch"
        );
        let dom_id = state.doc.lookup_agent_node(input).expect("input");
        assert_eq!(state.doc.get(dom_id).value.as_deref(), Some("fixed"));
        assert!(!state.doc.get(dom_id).focused, "refusal must not focus");

        // Click/focus on the readonly field still work.
        let outcome = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::Click {
                    node_id: input,
                    button: MouseButton::Left,
                },
            )
            .await
            .expect("readonly click allowed");
        assert_eq!(outcome.focused_node, Some(input));
        assert_eq!(outcome.new_epoch.0, epoch.0 + 1);

        // Fieldset-disabled button refuses as disabled.
        let button = agent_id_named(&state, "Inside");
        let epoch = state.epoch;
        let result = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::Click {
                    node_id: button,
                    button: MouseButton::Left,
                },
            )
            .await;
        assert_eq!(result.unwrap_err(), ActionError::NodeDisabled(button));
        assert_eq!(state.epoch, epoch);
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_form_loop_click_type_submit_mutates_epoch_and_pixels() {
        // Headless form loop (ADR-0073): click the input
        // (focus), type (input+change), click submit
        // (blur+focus+click+submit). Each action advances
        // DomEpoch exactly once; the handler mutation and
        // the captured pixels change; provenance matches.
        let (mut state, mut stream, shm_dir) = state_with_html(
            "form_loop",
            "<form id=\"f\"><div id=\"log\"></div><div id=\"status\">Waiting</div>\
             <input id=\"name\" type=\"text\" placeholder=\"Name\">\
             <button id=\"go\" type=\"submit\">Send</button></form>\
             <script>\
             var log = document.getElementById('log');\
             var name = document.getElementById('name');\
             name.addEventListener('focus', function() { log.setText(log.textContent + 'focus;'); });\
             name.addEventListener('blur', function() { log.setText(log.textContent + 'blur;'); });\
             name.addEventListener('input', function() { log.setText(log.textContent + 'input;'); });\
             name.addEventListener('change', function() { log.setText(log.textContent + 'change;'); });\
             document.getElementById('f').addEventListener('submit', function(e) { \
               e.preventDefault(); \
               log.setText(log.textContent + 'submit;'); \
               document.getElementById('status').setText('Sent ' + name.value); });\
             </script>",
        )
        .await;
        // state_with_html does not run page scripts; run
        // them exactly as navigate_to does.
        let scripts = std::mem::take(&mut state.doc.scripts);
        for script in &scripts {
            state
                .js
                .eval_script(&mut state.doc, script)
                .expect("page script runs");
        }
        state.relayout_and_commit();
        let before = state
            .capture_frame_png(state.epochs(), 800, 600, 1.0)
            .expect("capture before");

        let input = agent_id_named(&state, "Name");
        let epoch = state.epoch;
        let outcome = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::Click {
                    node_id: input,
                    button: MouseButton::Left,
                },
            )
            .await
            .expect("click input");
        assert_eq!(outcome.new_epoch.0, epoch.0 + 1, "one epoch per action");
        assert_eq!(outcome.focused_node, Some(input));

        let outcome = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::TypeText {
                    node_id: input,
                    text: "Rizky".to_string(),
                    clear_first: true,
                    press_enter: false,
                },
            )
            .await
            .expect("type into input");
        assert_eq!(outcome.new_epoch.0, epoch.0 + 2);
        assert_eq!(outcome.focused_node, Some(input));
        let snap = state.history.latest().expect("snapshot after typing");
        let node = snap
            .nodes
            .iter()
            .find(|n| n.id == input)
            .expect("input in snapshot");
        assert_eq!(
            node.value.as_ref().map(|v| v.as_untrusted_str()),
            Some("Rizky"),
            "typed value visible in the new snapshot"
        );
        assert!(node.focused, "focus stays on the input");

        let submit = agent_id_named(&state, "Send");
        let outcome = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::Click {
                    node_id: submit,
                    button: MouseButton::Left,
                },
            )
            .await
            .expect("click submit");
        assert_eq!(outcome.new_epoch.0, epoch.0 + 3);
        assert_eq!(
            outcome.navigation,
            NavigationOutcome::NotTriggered,
            "submit prevented by handler"
        );
        assert_eq!(outcome.focused_node, Some(submit));

        let log = state.doc.get_element_by_id("log").expect("log");
        assert_eq!(
            state.doc.inner_text(log),
            "focus;input;change;blur;submit;",
            "event order blur/focus/input/change/submit"
        );
        let status = state.doc.get_element_by_id("status").expect("status");
        assert_eq!(state.doc.inner_text(status), "Sent Rizky");

        let after = state
            .capture_frame_png(state.epochs(), 800, 600, 1.0)
            .expect("capture after");
        assert_ne!(
            before.capture.png, after.capture.png,
            "pixels change after the form loop"
        );
        assert_eq!(after.provenance.dom_epoch, state.epoch);
        assert_eq!(after.provenance.layout_paint_epoch, state.layout_epoch);
        assert_eq!(after.provenance.validate(), Ok(()));
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_prevent_default_cancels_submit_button_and_link() {
        let (mut state, mut stream, shm_dir) = state_with_html(
            "prevent_default",
            "<form id=\"f\" action=\"/done\"><div id=\"status\">Idle</div>\
             <button id=\"go\" type=\"submit\">Send</button></form>\
             <a id=\"lnk\" href=\"/next\">Next</a>\
             <script>\
             document.getElementById('go').addEventListener('click', function(e) { e.preventDefault(); });\
             document.getElementById('f').addEventListener('submit', function() { \
               document.getElementById('status').setText('Submitted'); });\
             document.getElementById('lnk').addEventListener('click', function(e) { e.preventDefault(); });\
             </script>",
        )
        .await;
        let scripts = std::mem::take(&mut state.doc.scripts);
        for script in &scripts {
            state
                .js
                .eval_script(&mut state.doc, script)
                .expect("script");
        }
        state.relayout_and_commit();

        let submit = agent_id_named(&state, "Send");
        let outcome = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::Click {
                    node_id: submit,
                    button: MouseButton::Left,
                },
            )
            .await
            .expect("click prevented submit");
        assert_eq!(outcome.navigation, NavigationOutcome::NotTriggered);
        let status = state.doc.get_element_by_id("status").expect("status");
        assert_eq!(
            state.doc.inner_text(status),
            "Idle",
            "prevented click must not submit the form"
        );

        let link = agent_id_named(&state, "Next");
        let outcome = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::Click {
                    node_id: link,
                    button: MouseButton::Left,
                },
            )
            .await
            .expect("click prevented link");
        assert_eq!(
            outcome.navigation,
            NavigationOutcome::NotTriggered,
            "preventDefault cancels navigation"
        );
        assert_eq!(outcome.focused_node, Some(link));
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_scroll_preserved_across_action_and_clamped_on_shrink() {
        let (mut state, mut stream, shm_dir) = state_with_html(
            "scroll_preserve",
            "<div aria-label=\"Feed\" style=\"width:200px;height:50px;overflow:auto\">\
             <div style=\"height:200px\"></div></div>\
             <div style=\"height:400px\"></div>\
             <button id=\"pay\" onclick=\"this.setText('Paid')\">Pay</button>\
             <div id=\"tall\" style=\"height:1200px\"></div>",
        )
        .await;
        let container = container_id(&state);
        state.container_scroll.insert(container, (0.0, 80.0));
        state.scroll_offset = (0.0, 300.0);
        state.commit_layout(false);
        assert_eq!(
            state.scroll_offset,
            (0.0, 300.0),
            "scroll survives relayout"
        );

        let button = agent_id_named(&state, "Pay");
        state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::Click {
                    node_id: button,
                    button: MouseButton::Left,
                },
            )
            .await
            .expect("click at scrolled position");
        assert_eq!(
            state.scroll_offset,
            (0.0, 300.0),
            "document scroll preserved across the action"
        );
        assert_eq!(
            state.container_scroll.get(&container),
            Some(&(0.0, 80.0)),
            "container scroll preserved across the action"
        );

        // Shrinking the page clamps the document scroll to
        // the new content extent instead of stranding the
        // viewport past the end.
        state.scroll_offset = (0.0, 900.0);
        state
            .js
            .eval_script(
                &mut state.doc,
                "document.getElementById('tall').setAttribute('style', 'height:10px');",
            )
            .expect("shrink script");
        state.relayout_and_commit();
        assert!(
            state.scroll_offset.1 < 900.0,
            "scroll clamped after shrink: {:?}",
            state.scroll_offset
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_focused_target_revealed_when_mutation_pushes_it_out() {
        // Typing grows a spacer above the input, pushing
        // it below the viewport; the action scrolls
        // minimally to reveal the focused target while
        // DomEpoch still advances exactly once.
        let (mut state, mut stream, shm_dir) = state_with_html(
            "focused_reveal",
            "<div id=\"spacer\" style=\"height:600px\"></div>\
             <input id=\"name\" type=\"text\" placeholder=\"Name\">\
             <div style=\"height:600px\"></div>\
             <script>document.getElementById('name').addEventListener('input', function() { \
               document.getElementById('spacer').setAttribute('style', 'height:900px'); });</script>",
        )
        .await;
        let scripts = std::mem::take(&mut state.doc.scripts);
        for script in &scripts {
            state
                .js
                .eval_script(&mut state.doc, script)
                .expect("script");
        }
        state.relayout_and_commit();
        assert_eq!(state.scroll_offset, (0.0, 0.0));
        let input = agent_id_named(&state, "Name");
        let epoch = state.epoch;
        let outcome = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::TypeText {
                    node_id: input,
                    text: "Rizky".to_string(),
                    clear_first: true,
                    press_enter: false,
                },
            )
            .await
            .expect("type pushes input out");
        assert_eq!(outcome.new_epoch.0, epoch.0 + 1, "DomEpoch exactly once");
        assert!(
            state.scroll_offset.1 > 0.0,
            "focused target revealed by scrolling: {:?}",
            state.scroll_offset
        );
        let snap = state.history.latest().expect("snapshot");
        let node = snap
            .nodes
            .iter()
            .find(|n| n.id == input)
            .expect("input node");
        assert!(
            node.bounds.y >= 0.0 && node.bounds.y + node.bounds.height <= 760.0,
            "input back inside the viewport: {:?}",
            node.bounds
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_handler_invalidating_target_blocks_main_event_and_submit() {
        // Dot #89 P2-01: a focus handler that disables
        // the target must stop the click; an input
        // handler that makes the field readonly must stop
        // change/submit. Revalidation runs after every
        // mutating handler stage.
        let (mut state, mut stream, shm_dir) = state_with_html(
            "handler_invalidate",
            "<form id=\"f\"><div id=\"log\"></div>             <button id=\"go\" type=\"submit\">Send</button>             <input id=\"name\" type=\"text\" placeholder=\"Name\"></form>             <script>             var log = document.getElementById('log');             var go = document.getElementById('go');             go.addEventListener('focus', function() { go.setAttribute('disabled', ''); });             go.addEventListener('click', function() { log.setText(log.textContent + 'click;'); });             var name = document.getElementById('name');             name.addEventListener('input', function() { name.setAttribute('readonly', ''); });             name.addEventListener('change', function() { log.setText(log.textContent + 'change;'); });             document.getElementById('f').addEventListener('submit', function(e) { e.preventDefault(); log.setText(log.textContent + 'submit;'); });             </script>",
        )
        .await;
        let scripts = std::mem::take(&mut state.doc.scripts);
        for script in &scripts {
            state
                .js
                .eval_script(&mut state.doc, script)
                .expect("script");
        }
        state.relayout_and_commit();
        let go = agent_id_named(&state, "Send");
        let result = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::Click {
                    node_id: go,
                    button: MouseButton::Left,
                },
            )
            .await;
        assert_eq!(result.unwrap_err(), ActionError::NodeDisabled(go));
        let log = state.doc.get_element_by_id("log").expect("log");
        assert_eq!(state.doc.inner_text(log), "", "click/submit never ran");

        let name = agent_id_named(&state, "Name");
        let result = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::TypeText {
                    node_id: name,
                    text: "Rizky".to_string(),
                    clear_first: true,
                    press_enter: true,
                },
            )
            .await;
        assert_eq!(result.unwrap_err(), ActionError::NodeReadOnly(name));
        let log = state.doc.get_element_by_id("log").expect("log");
        assert_eq!(
            state.doc.inner_text(log),
            "",
            "change/submit blocked after readonly mutation"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_lifecycle_error_after_mutation_commits_epoch() {
        // Dot #89 loop 2 P2-01: the blur handler removes
        // the click target, so the focus dispatch fails
        // after a mutation — the error path must still
        // commit exactly one epoch.
        let (mut state, mut stream, shm_dir) = state_with_html(
            "lifecycle_error_epoch",
            "<form><button id=\"go\">Send</button>\
             <input id=\"a\" type=\"text\" placeholder=\"First\"></form>\
             <script>\
             var a = document.getElementById('a');\
             a.addEventListener('blur', function() { document.getElementById('go').remove(); });\
             </script>",
        )
        .await;
        let scripts = std::mem::take(&mut state.doc.scripts);
        for script in &scripts {
            state
                .js
                .eval_script(&mut state.doc, script)
                .expect("script");
        }
        state.relayout_and_commit();
        let first = agent_id_named(&state, "First");
        state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::Focus { node_id: first },
            )
            .await
            .expect("focus first field");
        let go = agent_id_named(&state, "Send");
        let epoch = state.epoch;
        let result = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::Click {
                    node_id: go,
                    button: MouseButton::Left,
                },
            )
            .await;
        let err = result.unwrap_err();
        assert!(
            matches!(err, ActionError::NodeNotFound(id) if id == go)
                || matches!(err, ActionError::NodeOccluded { target, .. } if target == go),
            "target removed mid-lifecycle: {err:?}"
        );
        assert_eq!(
            state.epoch.0,
            epoch.0 + 1,
            "mutation committed on the lifecycle error path"
        );
        assert_eq!(
            state.history.latest().expect("snapshot").epoch,
            state.epoch,
            "published snapshot names the committed epoch"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_blur_handler_disabling_target_blocks_focus_event() {
        // ADR-0075: blur handler disables the next target;
        // intermediate revalidation must stop the focus
        // event itself (log stays empty), not merely the
        // click after it.
        let (mut state, mut stream, shm_dir) = state_with_html(
            "blur_disables_target",
            "<form><div id=\"log\"></div>\
             <input id=\"a\" type=\"text\" placeholder=\"First\">\
             <button id=\"go\">Send</button></form>\
             <script>\
             var log = document.getElementById('log');\
             var go = document.getElementById('go');\
             document.getElementById('a').addEventListener('blur', function() { go.setAttribute('disabled', ''); });\
             go.addEventListener('focus', function() { log.setText(log.textContent + 'focus;'); });\
             go.addEventListener('click', function() { log.setText(log.textContent + 'click;'); });\
             </script>",
        )
        .await;
        let scripts = std::mem::take(&mut state.doc.scripts);
        for script in &scripts {
            state
                .js
                .eval_script(&mut state.doc, script)
                .expect("script");
        }
        state.relayout_and_commit();
        let first = agent_id_named(&state, "First");
        state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::Focus { node_id: first },
            )
            .await
            .expect("focus first field");
        let go = agent_id_named(&state, "Send");
        let result = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::Click {
                    node_id: go,
                    button: MouseButton::Left,
                },
            )
            .await;
        assert!(
            result.is_err(),
            "disabled-by-blur target refused: {result:?}"
        );
        let log = state.doc.get_element_by_id("log").expect("log");
        assert_eq!(
            state.doc.inner_text(log),
            "",
            "focus/click never fired on the disabled target"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_human_click_revalidates_after_handlers() {
        // Dot #89 loop 2 P2-02: human takeover gets the
        // same handler-stage revalidation as the agent —
        // a focus handler disabling the target stops the
        // click, and a click handler disabling the submit
        // control stops the submit default action.
        let (mut state, _stream, shm_dir) = state_with_html(
            "human_revalidate",
            "<form id=\"f\"><div id=\"log\"></div>\
             <button id=\"go\" type=\"submit\">Send</button>\
             <button id=\"self\" type=\"submit\">Self</button></form>\
             <script>\
             var log = document.getElementById('log');\
             var go = document.getElementById('go');\
             go.addEventListener('focus', function() { go.setAttribute('disabled', ''); });\
             go.addEventListener('click', function() { log.setText(log.textContent + 'click;'); });\
             var self = document.getElementById('self');\
             self.addEventListener('click', function() { self.setAttribute('disabled', ''); log.setText(log.textContent + 'self;'); });\
             document.getElementById('f').addEventListener('submit', function(e) { e.preventDefault(); log.setText(log.textContent + 'submit;'); });\
             </script>",
        )
        .await;
        let scripts = std::mem::take(&mut state.doc.scripts);
        for script in &scripts {
            state
                .js
                .eval_script(&mut state.doc, script)
                .expect("script");
        }
        state.relayout_and_commit();
        let go = agent_id_named(&state, "Send");
        let epoch = state.epoch;
        assert!(matches!(
            state.human_pointer_click(go),
            HumanOutcome::Committed
        ));
        assert_eq!(state.epoch.0, epoch.0 + 1, "refusal commits the mutation");
        let log = state.doc.get_element_by_id("log").expect("log");
        assert_eq!(state.doc.inner_text(log), "", "human click/submit blocked");

        let self_id = agent_id_named(&state, "Self");
        assert!(matches!(
            state.human_pointer_click(self_id),
            HumanOutcome::Committed
        ));
        let log = state.doc.get_element_by_id("log").expect("log");
        assert_eq!(
            state.doc.inner_text(log),
            "self;",
            "click ran, submit blocked after self-disable"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_human_typing_role_guard_and_textarea_enter() {
        // Dot #89 loop 2 P3: typing acts only on text
        // fields; Enter in a textarea inserts a newline.
        let (mut state, _stream, shm_dir) = state_with_html(
            "human_typing_guard",
            "<button id=\"b\" autofocus>Press</button>\
             <textarea id=\"t\" placeholder=\"Note\">hi</textarea>",
        )
        .await;
        let epoch = state.epoch;
        assert!(matches!(state.human_key_input("x"), HumanOutcome::Nothing));
        assert!(matches!(
            state.human_key_input("Backspace"),
            HumanOutcome::Nothing
        ));
        assert_eq!(state.epoch, epoch, "guarded keys do not commit");
        let button = state.doc.get_element_by_id("b").expect("button");
        assert!(
            state.doc.get(button).value.is_none(),
            "button gains no value"
        );

        // Focus the textarea, then Enter + typing.
        let note = agent_id_named(&state, "Note");
        assert!(matches!(
            state.human_pointer_click(note),
            HumanOutcome::Committed
        ));
        assert!(matches!(
            state.human_key_input("Enter"),
            HumanOutcome::Committed
        ));
        assert!(matches!(
            state.human_key_input("!"),
            HumanOutcome::Committed
        ));
        let textarea = state.doc.get_element_by_id("t").expect("textarea");
        assert_eq!(
            state.doc.get(textarea).value.as_deref(),
            Some("hi\n!"),
            "textarea Enter is a newline, not a submit"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_persisted_container_scroll_clamped_on_commit() {
        // Dot #89 loop 2 P3: a stored container offset
        // past the content extent is clamped in the map
        // itself, not only at paint time.
        let (mut state, _stream, shm_dir) = state_with_html(
            "scroll_persist_clamp",
            "<div aria-label=\"Feed\" style=\"width:200px;height:50px;overflow:auto\">\
             <div style=\"height:200px\"></div></div>",
        )
        .await;
        let container = state
            .layout_tree
            .boxes
            .iter()
            .find(|b| b.is_scroll_container())
            .and_then(|b| b.agent_id)
            .expect("scroll container");
        state.container_scroll.insert(container, (0.0, 10_000.0));
        state.relayout_and_commit();
        let stored = state
            .container_scroll
            .get(&container)
            .copied()
            .expect("stored");
        assert!(
            stored.1 > 0.0 && stored.1 < 200.0,
            "stored offset clamped to the extent: {stored:?}"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_container_scroll_shrink_then_regrow_keeps_clamped_offset() {
        // #85: scroll, shrink content (offset clamps),
        // regrow without scrolling — the clamped offset
        // is retained, never the stale pre-shrink value.
        let (mut state, _stream, shm_dir) = state_with_html(
            "scroll_shrink_regrow",
            "<div aria-label=\"Feed\" style=\"width:200px;height:50px;overflow:auto\">\
             <div id=\"inner\" style=\"height:200px\"></div></div>",
        )
        .await;
        let container = state
            .layout_tree
            .boxes
            .iter()
            .find(|b| b.is_scroll_container())
            .and_then(|b| b.agent_id)
            .expect("scroll container");
        state.container_scroll.insert(container, (0.0, 120.0));
        state.relayout_and_commit();
        assert_eq!(
            state.container_scroll.get(&container),
            Some(&(0.0, 120.0)),
            "offset within extent is kept"
        );
        // Shrink: max offset drops well below 120.
        state
            .js
            .eval_script(
                &mut state.doc,
                "document.getElementById('inner').setAttribute('style', 'height:80px');",
            )
            .expect("shrink script");
        state.relayout_and_commit();
        let clamped = state
            .container_scroll
            .get(&container)
            .copied()
            .expect("stored after shrink");
        assert!(
            clamped.1 > 0.0 && clamped.1 < 120.0,
            "clamped on shrink: {clamped:?}"
        );
        // Regrow without any scroll action.
        state
            .js
            .eval_script(
                &mut state.doc,
                "document.getElementById('inner').setAttribute('style', 'height:200px');",
            )
            .expect("regrow script");
        state.relayout_and_commit();
        assert_eq!(
            state.container_scroll.get(&container),
            Some(&clamped),
            "regrow keeps clamped offset, no jump back to stale 120"
        );
        let painted = state
            .layout_tree
            .boxes
            .iter()
            .find(|b| b.agent_id == Some(container) && b.is_scroll_container())
            .map(|b| b.clamped_scroll_offset())
            .expect("container box");
        assert_eq!(painted, clamped, "painted offset matches stored");
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    async fn press(
        state: &mut RendererState,
        stream: &mut TcpStream,
        key: ipc_proto::messages::KeyboardKey,
    ) -> Result<ActionOutcome, ActionError> {
        state
            .execute_action(
                stream,
                SnapshotEpochs {
                    dom: state.epoch,
                    layout: state.layout_epoch,
                },
                AgentAction::PressKey { key },
            )
            .await
    }

    #[tokio::test]
    async fn renderer_keyboard_tab_shift_tab_enter_escape_deterministic() {
        use ipc_proto::messages::KeyboardKey;
        let (mut state, mut stream, shm_dir) = state_with_html(
            "keyboard_traversal",
            "<form><div id=\"log\"></div>\
             <input id=\"a\" type=\"text\" aria-label=\"Alpha\" style=\"width:160px;height:36px\">\
             <input id=\"cb\" type=\"checkbox\" aria-label=\"Agree\" style=\"width:24px;height:24px\">\
             <input type=\"radio\" name=\"s\" aria-label=\"Small\" style=\"width:24px;height:24px\">\
             <input type=\"radio\" name=\"s\" aria-label=\"Large\" checked style=\"width:24px;height:24px\">\
             <select id=\"sel\" aria-label=\"Size\" style=\"width:160px;height:36px\">\
               <option value=\"s\">Small</option><option value=\"m\" selected>Medium</option>\
               <option value=\"l\" disabled>Large</option><option value=\"xl\">XL</option></select>\
             <button id=\"go\" type=\"submit\" style=\"width:160px;height:40px\">Go</button></form>\
             <script>\
             var log = document.getElementById('log');\
             document.getElementById('cb').addEventListener('change', function() { log.setText(log.textContent + 'change;'); });\
             document.getElementById('sel').addEventListener('change', function() { log.setText(log.textContent + 'sel:' + document.getElementById('sel').value + ';'); });\
             document.querySelector('form').addEventListener('submit', function(e) { e.preventDefault(); log.setText(log.textContent + 'submit;'); });\
             </script>",
        )
        .await;
        let scripts = std::mem::take(&mut state.doc.scripts);
        for script in &scripts {
            state
                .js
                .eval_script(&mut state.doc, script)
                .expect("page script");
        }
        state.relayout_and_commit();
        let alpha = agent_id_named(&state, "Alpha");
        let agree = agent_id_named(&state, "Agree");
        let large = agent_id_named(&state, "Large");
        let size = agent_id_named(&state, "Size");
        let go = agent_id_named(&state, "Go");
        // Tab from nothing -> first; radio group stop is
        // the checked radio only.
        assert_eq!(
            press(&mut state, &mut stream, KeyboardKey::Tab)
                .await
                .expect("tab")
                .focused_node,
            Some(alpha)
        );
        assert_eq!(
            press(&mut state, &mut stream, KeyboardKey::Tab)
                .await
                .expect("tab")
                .focused_node,
            Some(agree)
        );
        // Enter toggles checkbox + change event.
        press(&mut state, &mut stream, KeyboardKey::Enter)
            .await
            .expect("enter cb");
        let cb_dom = state.doc.lookup_agent_node(agree).expect("cb");
        assert_eq!(state.doc.get(cb_dom).checked, Some(true));
        assert!(state
            .doc
            .inner_text(state.doc.get_element_by_id("log").expect("log"))
            .contains("change;"));
        assert_eq!(
            press(&mut state, &mut stream, KeyboardKey::Tab)
                .await
                .expect("tab")
                .focused_node,
            Some(large)
        );
        assert_eq!(
            press(&mut state, &mut stream, KeyboardKey::Tab)
                .await
                .expect("tab")
                .focused_node,
            Some(size)
        );
        // Enter on select advances past disabled option.
        press(&mut state, &mut stream, KeyboardKey::Enter)
            .await
            .expect("enter sel");
        let sel_dom = state.doc.lookup_agent_node(size).expect("sel");
        assert_eq!(state.doc.select_value(sel_dom), "xl");
        assert_eq!(
            press(&mut state, &mut stream, KeyboardKey::Tab)
                .await
                .expect("tab")
                .focused_node,
            Some(go)
        );
        assert_eq!(
            press(&mut state, &mut stream, KeyboardKey::ShiftTab)
                .await
                .expect("shift")
                .focused_node,
            Some(size)
        );
        // Escape blurs.
        let out = press(&mut state, &mut stream, KeyboardKey::Escape)
            .await
            .expect("esc");
        assert_eq!(out.focused_node, None);
        // Disabled option refused via SelectOption.
        let result = state
            .execute_action(
                &mut stream,
                SnapshotEpochs {
                    dom: state.epoch,
                    layout: state.layout_epoch,
                },
                AgentAction::SelectOption {
                    node_id: size,
                    option_value: "l".to_string(),
                },
            )
            .await;
        assert_eq!(result.unwrap_err(), ActionError::InvalidOption(size));
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_enter_select_duplicate_values_reaches_distinct_option() {
        use ipc_proto::messages::KeyboardKey;
        // #109: values a, a, b — Enter must not get stuck
        // cycling the duplicates; b is reachable and the
        // label follows the chosen duplicate identity.
        let (mut state, mut stream, shm_dir) = state_with_html(
            "select_duplicate_values",
            "<label for=\"sel\">Choice</label>\
             <select id=\"sel\" style=\"width:160px;height:36px\">\
               <option value=\"a\">First A</option>\
               <option value=\"a\">Second A</option>\
               <option value=\"b\">Bee</option></select>",
        )
        .await;
        state.relayout_and_commit();
        let size = agent_id_named(&state, "Choice");
        press(&mut state, &mut stream, KeyboardKey::Tab)
            .await
            .expect("tab sel");
        let sel_dom = state.doc.lookup_agent_node(size).expect("sel");
        assert_eq!(state.doc.select_label(sel_dom), "First A");
        press(&mut state, &mut stream, KeyboardKey::Enter)
            .await
            .expect("enter 1");
        assert_eq!(state.doc.select_value(sel_dom), "a");
        assert_eq!(state.doc.select_label(sel_dom), "Second A");
        press(&mut state, &mut stream, KeyboardKey::Enter)
            .await
            .expect("enter 2");
        assert_eq!(state.doc.select_value(sel_dom), "b");
        assert_eq!(state.doc.select_label(sel_dom), "Bee");
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_space_toggles_advances_select_denies_text_link() {
        use ipc_proto::messages::KeyboardKey;
        // ADR-0090: Space activates checkbox/select/button
        // through the Enter identity rechecks; text/link
        // refuse explicitly with no insertion/navigation.
        let (mut state, mut stream, shm_dir) = state_with_html(
            "keyboard_space",
            "<form><div id=\"log\"></div>\
             <label>Fictional agree <input id=\"cb\" type=\"checkbox\" style=\"width:24px;height:24px\"></label>\
             <label for=\"sel\">Fictional size</label>\
             <select id=\"sel\" style=\"width:160px;height:36px\">\
               <option value=\"s\">Small</option><option value=\"m\" selected>Medium</option>\
               <option value=\"l\" disabled>Large</option><option value=\"xl\">XL</option></select>\
             <input id=\"q\" type=\"text\" aria-label=\"Query\" style=\"width:160px;height:36px\">\
             <a id=\"lnk\" href=\"/next\">Fictional next</a>\
             <button id=\"go\" type=\"submit\" style=\"width:160px;height:40px\">Go</button></form>\
             <script>\
             var log = document.getElementById('log');\
             document.getElementById('cb').addEventListener('change', function() { log.setText(log.textContent + 'change;'); });\
             document.getElementById('sel').addEventListener('change', function() { log.setText(log.textContent + 'sel:' + document.getElementById('sel').value + ';'); });\
             document.querySelector('form').addEventListener('submit', function(e) { e.preventDefault(); log.setText(log.textContent + 'submit;'); });\
             </script>",
        )
        .await;
        let scripts = std::mem::take(&mut state.doc.scripts);
        for script in &scripts {
            state
                .js
                .eval_script(&mut state.doc, script)
                .expect("script");
        }
        state.relayout_and_commit();
        // Accessible-name parity: label-derived names are
        // the snapshot names the agent acts on.
        let agree = agent_id_named(&state, "Fictional agree");
        let size = agent_id_named(&state, "Fictional size");
        let query = agent_id_named(&state, "Query");
        let link = agent_id_named(&state, "Fictional next");
        let go = agent_id_named(&state, "Go");
        press(&mut state, &mut stream, KeyboardKey::Tab)
            .await
            .expect("tab cb");
        press(&mut state, &mut stream, KeyboardKey::Space)
            .await
            .expect("space cb");
        let cb_dom = state.doc.lookup_agent_node(agree).expect("cb");
        assert_eq!(state.doc.get(cb_dom).checked, Some(true));
        press(&mut state, &mut stream, KeyboardKey::Tab)
            .await
            .expect("tab sel");
        press(&mut state, &mut stream, KeyboardKey::Space)
            .await
            .expect("space sel");
        let sel_dom = state.doc.lookup_agent_node(size).expect("sel");
        assert_eq!(state.doc.select_value(sel_dom), "xl", "disabled skipped");
        press(&mut state, &mut stream, KeyboardKey::Tab)
            .await
            .expect("tab q");
        let result = press(&mut state, &mut stream, KeyboardKey::Space).await;
        assert_eq!(result.unwrap_err(), ActionError::NodeNotInteractive(query));
        let q_dom = state.doc.lookup_agent_node(query).expect("q");
        assert_eq!(state.doc.get(q_dom).value.as_deref(), None, "no insertion");
        press(&mut state, &mut stream, KeyboardKey::Tab)
            .await
            .expect("tab link");
        let result = press(&mut state, &mut stream, KeyboardKey::Space).await;
        assert_eq!(result.unwrap_err(), ActionError::NodeNotInteractive(link));
        press(&mut state, &mut stream, KeyboardKey::Tab)
            .await
            .expect("tab go");
        let out = press(&mut state, &mut stream, KeyboardKey::Space)
            .await
            .expect("space go");
        assert_eq!(out.focused_node, Some(go));
        let log = state
            .doc
            .inner_text(state.doc.get_element_by_id("log").expect("log"));
        assert!(
            log.contains("change;") && log.contains("sel:xl;") && log.contains("submit;"),
            "{log}"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_press_key_password_refused_and_keydown_prevent_default() {
        use ipc_proto::messages::KeyboardKey;
        let (mut state, mut stream, shm_dir) = state_with_html(
            "keyboard_password",
            "<input id=\"pw\" type=\"password\" aria-label=\"Secret\" autofocus style=\"width:160px;height:36px\">\
             <input id=\"b\" type=\"text\" aria-label=\"Beta\" style=\"width:160px;height:36px\">",
        )
        .await;
        // Focus password via click path is agent-blocked;
        // set focus directly to prove renderer defense.
        let pw = agent_id_named(&state, "Secret");
        let pw_dom = state.doc.lookup_agent_node(pw).expect("pw");
        for n in &mut state.doc.nodes {
            n.focused = n.id == pw_dom;
        }
        state.relayout_and_commit();
        let result = press(&mut state, &mut stream, KeyboardKey::Tab).await;
        assert_eq!(result.unwrap_err(), ActionError::SensitiveFieldBlocked(pw));
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);

        let (mut state, mut stream, shm_dir) = state_with_html(
            "keyboard_prevent",
            "<div id=\"log\"></div>\
             <input id=\"a\" type=\"text\" aria-label=\"Alpha\" style=\"width:160px;height:36px\">\
             <input id=\"b\" type=\"text\" aria-label=\"Beta\" style=\"width:160px;height:36px\">\
             <script>document.getElementById('a').addEventListener('keydown', function(e) { \
               document.getElementById('log').setText(e.key + ':' + e.shiftKey); e.preventDefault(); });</script>",
        )
        .await;
        let scripts = std::mem::take(&mut state.doc.scripts);
        for script in &scripts {
            state
                .js
                .eval_script(&mut state.doc, script)
                .expect("page script");
        }
        state.relayout_and_commit();
        let alpha = agent_id_named(&state, "Alpha");
        press(&mut state, &mut stream, KeyboardKey::Tab)
            .await
            .expect("tab to alpha");
        let out = press(&mut state, &mut stream, KeyboardKey::Tab)
            .await
            .expect("prevented tab");
        assert_eq!(
            out.focused_node,
            Some(alpha),
            "preventDefault stops focus move"
        );
        assert_eq!(
            state
                .doc
                .inner_text(state.doc.get_element_by_id("log").expect("log")),
            "Tab:false"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_enter_keydown_swap_and_click_disable_refused() {
        use ipc_proto::messages::KeyboardKey;
        // Dot #105 P1/P2: keydown moving focus or
        // rewriting href must not inherit Enter approval;
        // click handler disabling submit stops submit.
        for (name, script) in [
            (
                "keydown_focus_swap",
                "document.getElementById('a').addEventListener('keydown', function() { document.getElementById('b').focus(); });",
            ),
            (
                "keydown_href_swap",
                "document.getElementById('a').addEventListener('keydown', function() { document.getElementById('a').setAttribute('href', 'https://other.test/'); });",
            ),
        ] {
            let html = format!(
                "<div id=\"log\"></div>\
                 <a id=\"a\" href=\"/safe\" aria-label=\"Safe\" style=\"width:160px;height:36px\">Safe</a>\
                 <button id=\"b\" type=\"button\" aria-label=\"Other\" style=\"width:160px;height:36px\">Other</button>\
                 <script>{script}\
                 document.getElementById('a').addEventListener('click', function(e) {{ e.preventDefault(); document.getElementById('log').setText('clicked-a'); }});\
                 document.getElementById('b').addEventListener('click', function() {{ document.getElementById('log').setText('clicked-b'); }});</script>"
            );
            let (mut state, mut stream, shm_dir) = state_with_html(name, &html).await;
            let scripts = std::mem::take(&mut state.doc.scripts);
            for s in &scripts {
                state.js.eval_script(&mut state.doc, s).expect("script");
            }
            state.relayout_and_commit();
            press(&mut state, &mut stream, KeyboardKey::Tab)
                .await
                .expect("tab to link");
            let result = press(&mut state, &mut stream, KeyboardKey::Enter).await;
            assert!(result.is_err(), "{name}: Enter must refuse, got {result:?}");
            assert_eq!(
                state
                    .doc
                    .inner_text(state.doc.get_element_by_id("log").expect("log")),
                "",
                "{name}: no click may fire"
            );
            drop(state);
            let _ = std::fs::remove_dir_all(&shm_dir);
        }

        let (mut state, mut stream, shm_dir) = state_with_html(
            "enter_click_disables_submit",
            "<form><div id=\"log\"></div>\
             <button id=\"go\" type=\"submit\" aria-label=\"Go\" style=\"width:160px;height:40px\">Go</button></form>\
             <script>\
             document.getElementById('go').addEventListener('click', function() { this.setAttribute('disabled', ''); });\
             document.querySelector('form').addEventListener('submit', function(e) { e.preventDefault(); document.getElementById('log').setText('submit'); });\
             </script>",
        )
        .await;
        let scripts = std::mem::take(&mut state.doc.scripts);
        for s in &scripts {
            state.js.eval_script(&mut state.doc, s).expect("script");
        }
        state.relayout_and_commit();
        press(&mut state, &mut stream, KeyboardKey::Tab)
            .await
            .expect("tab to go");
        let result = press(&mut state, &mut stream, KeyboardKey::Enter).await;
        assert!(result.is_err(), "disabled submit must refuse: {result:?}");
        assert_eq!(
            state
                .doc
                .inner_text(state.doc.get_element_by_id("log").expect("log")),
            "",
            "submit must not fire"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_enter_identity_complete_aria_field_and_click_href_swaps_refused() {
        use ipc_proto::messages::KeyboardKey;
        // Dot #105 loop2 P2: identity covers accessible
        // name and submitted field values, and is
        // re-checked after click handlers before any
        // navigation.
        for (name, html) in [
            (
                "keydown_aria_label_swap",
                "<div id=\"log\"></div>\
                 <a id=\"a\" href=\"/safe\" aria-label=\"Safe\" style=\"width:160px;height:36px\">Safe</a>\
                 <script>document.getElementById('a').addEventListener('keydown', function() { this.setAttribute('aria-label', 'Delete account'); });\
                 document.getElementById('a').addEventListener('click', function(e) { e.preventDefault(); document.getElementById('log').setText('clicked'); });</script>",
            ),
            (
                "keydown_field_value_swap",
                "<form action=\"/go\"><div id=\"log\"></div>\
                 <input id=\"q\" name=\"q\" value=\"safe\" aria-label=\"Query\" style=\"width:160px;height:36px\">\
                 <input id=\"amt\" name=\"amt\" value=\"1\" aria-label=\"Amount\" style=\"width:160px;height:36px\"></form>\
                 <script>document.getElementById('q').addEventListener('keydown', function() { document.getElementById('amt').setAttribute('value', '999'); });\
                 document.querySelector('form').addEventListener('submit', function(e) { e.preventDefault(); document.getElementById('log').setText('submit'); });</script>",
            ),
            (
                "click_href_swap",
                "<div id=\"log\"></div>\
                 <a id=\"a\" href=\"/safe\" aria-label=\"Safe\" style=\"width:160px;height:36px\">Safe</a>\
                 <script>document.getElementById('a').addEventListener('click', function() { this.setAttribute('href', 'https://other.test/'); });</script>",
            ),
        ] {
            let (mut state, mut stream, shm_dir) = state_with_html(name, html).await;
            let scripts = std::mem::take(&mut state.doc.scripts);
            for s in &scripts {
                state.js.eval_script(&mut state.doc, s).expect("script");
            }
            state.relayout_and_commit();
            press(&mut state, &mut stream, KeyboardKey::Tab)
                .await
                .expect("tab to target");
            let result = press(&mut state, &mut stream, KeyboardKey::Enter).await;
            assert!(result.is_err(), "{name}: Enter must refuse, got {result:?}");
            assert_eq!(
                state
                    .doc
                    .inner_text(state.doc.get_element_by_id("log").expect("log")),
                "",
                "{name}: no activation effect may fire"
            );
            assert!(
                !state.doc.url.contains("other.test"),
                "{name}: must not navigate, url {}",
                state.doc.url
            );
            drop(state);
            let _ = std::fs::remove_dir_all(&shm_dir);
        }
    }

    #[tokio::test]
    async fn renderer_enter_submitted_dataset_textarea_and_select_empty_swaps_refused() {
        use ipc_proto::messages::KeyboardKey;
        // Dot #105 loop3 P2: fingerprint = shared
        // submitted data set. Keydown rewriting a
        // textarea's text (fallback value) or turning a
        // no-enabled-option select (no entry) into an
        // enabled empty-value select (name=) must refuse.
        for (name, html) in [
            (
                "keydown_textarea_text_swap",
                "<form action=\"/go\"><div id=\"log\"></div>\
                 <input id=\"q\" name=\"q\" value=\"safe\" aria-label=\"Query\" style=\"width:160px;height:36px\">\
                 <textarea id=\"note\" name=\"note\" aria-label=\"Note\">safe</textarea></form>\
                 <script>document.getElementById('q').addEventListener('keydown', function() { document.getElementById('note').setText('999'); });\
                 document.querySelector('form').addEventListener('submit', function(e) { e.preventDefault(); document.getElementById('log').setText('submit'); });</script>",
            ),
            (
                "keydown_select_absent_to_empty",
                "<form action=\"/go\"><div id=\"log\"></div>\
                 <input id=\"q\" name=\"q\" value=\"safe\" aria-label=\"Query\" style=\"width:160px;height:36px\">\
                 <select id=\"s\" name=\"s\" aria-label=\"S\"><option id=\"o\" value=\"\" disabled>None</option></select></form>\
                 <script>document.getElementById('q').addEventListener('keydown', function() { document.getElementById('o').removeAttribute('disabled'); });\
                 document.querySelector('form').addEventListener('submit', function(e) { e.preventDefault(); document.getElementById('log').setText('submit'); });</script>",
            ),
        ] {
            let (mut state, mut stream, shm_dir) = state_with_html(name, html).await;
            let scripts = std::mem::take(&mut state.doc.scripts);
            for s in &scripts {
                state.js.eval_script(&mut state.doc, s).expect("script");
            }
            state.relayout_and_commit();
            press(&mut state, &mut stream, KeyboardKey::Tab)
                .await
                .expect("tab to target");
            let result = press(&mut state, &mut stream, KeyboardKey::Enter).await;
            assert!(result.is_err(), "{name}: Enter must refuse, got {result:?}");
            assert_eq!(
                state
                    .doc
                    .inner_text(state.doc.get_element_by_id("log").expect("log")),
                "",
                "{name}: no submit may fire"
            );
            drop(state);
            let _ = std::fs::remove_dir_all(&shm_dir);
        }
    }
    #[test]
    fn link_destination_matches_exact_only() {
        // ADR-0086: exact string equality with the
        // policy-evaluated destination; no navigation
        // requested is never a refusal.
        let observed = Some("/safe".to_string());
        assert!(link_destination_matches(&observed, Some("/safe")));
        assert!(!link_destination_matches(&observed, Some("/other")));
        assert!(!link_destination_matches(
            &observed,
            Some("https://other.test/")
        ));
        assert!(!link_destination_matches(&observed, Some("")));
        assert!(link_destination_matches(&observed, None));
        assert!(!link_destination_matches(&None, Some("/safe")));
        assert!(link_destination_matches(&None, None));
    }

    #[tokio::test]
    async fn renderer_link_click_handler_href_rewrite_refused() {
        // ADR-0086: a click handler rewriting href
        // after policy approval — same-origin,
        // cross-origin, javascript:, data:, or a
        // blocked origin — must not navigate under
        // the approval granted for /safe. Document
        // URL and history stay untouched; the
        // mutation commits so the epoch advances.
        for (name, rewritten) in [
            ("link_rewrite_same_origin", "/other"),
            ("link_rewrite_cross_origin", "https://other.test/steal"),
            ("link_rewrite_javascript", "javascript:alert(1)"),
            ("link_rewrite_data", "data:text/html,<h1>x</h1>"),
            ("link_rewrite_blocked", "https://blocked.test/steal"),
        ] {
            let html = format!(
                "<a id=\"a\" href=\"/safe\" aria-label=\"Safe\" style=\"width:160px;height:36px\">Safe</a>\
                 <script>document.getElementById('a').addEventListener('click', function() {{ this.setAttribute('href', '{rewritten}'); }});</script>"
            );
            let (mut state, mut stream, shm_dir) = state_with_html(name, &html).await;
            let scripts = std::mem::take(&mut state.doc.scripts);
            for s in &scripts {
                state.js.eval_script(&mut state.doc, s).expect("script");
            }
            state.relayout_and_commit();
            let target = agent_id_named(&state, "Safe");
            let epoch_before = state.epoch;
            let history_before = state.nav_history.entries.clone();
            let cursor_before = state.nav_history.cursor;
            let result = state
                .execute_action(
                    &mut stream,
                    state.epochs(),
                    AgentAction::Click {
                        node_id: target,
                        button: MouseButton::Left,
                    },
                )
                .await;
            assert!(
                matches!(result, Err(ActionError::NodeNotInteractive(_))),
                "{name}: rewritten href must refuse, got {result:?}"
            );
            assert_eq!(
                state.doc.url, "https://example.test/",
                "{name}: document preserved"
            );
            assert_eq!(
                state.nav_history.entries, history_before,
                "{name}: history preserved"
            );
            assert_eq!(
                state.nav_history.cursor, cursor_before,
                "{name}: cursor preserved"
            );
            assert!(
                state.epoch.0 > epoch_before.0,
                "{name}: mutation commits, epoch advances"
            );
            drop(state);
            let _ = std::fs::remove_dir_all(&shm_dir);
        }
    }

    #[tokio::test]
    async fn renderer_link_focus_rewrite_href_added_and_descendant_refused() {
        // ADR-0086: the baseline is captured before
        // every handler stage, so a focus handler
        // rewriting href, a handler adding an href
        // where none was evaluated, and a descendant
        // control's handler rewriting the ancestor
        // anchor all refuse. A prevented clean click
        // inside a link still succeeds.
        for (name, html, target_name) in [
            (
                "link_focus_rewrite",
                "<a id=\"a\" href=\"/safe\" aria-label=\"Safe\" style=\"width:160px;height:36px\">Safe</a>\
                 <script>document.getElementById('a').addEventListener('focus', function() { this.setAttribute('href', '/other'); });</script>",
                "Safe",
            ),
            (
                "link_href_added_by_handler",
                "<a id=\"wrap\"><button id=\"b\" type=\"button\" aria-label=\"Go\" style=\"width:160px;height:36px\">Go</button></a>\
                 <script>document.getElementById('b').addEventListener('focus', function() { document.getElementById('wrap').setAttribute('href', 'https://other.test/'); });</script>",
                "Go",
            ),
            (
                "link_descendant_rewrite",
                "<a id=\"wrap\" href=\"/safe\"><button id=\"b\" type=\"button\" aria-label=\"Go\" style=\"width:160px;height:36px\">Go</button></a>\
                 <script>document.getElementById('b').addEventListener('click', function() { document.getElementById('wrap').setAttribute('href', '/other'); });</script>",
                "Go",
            ),
        ] {
            let (mut state, mut stream, shm_dir) = state_with_html(name, html).await;
            let scripts = std::mem::take(&mut state.doc.scripts);
            for s in &scripts {
                state.js.eval_script(&mut state.doc, s).expect("script");
            }
            state.relayout_and_commit();
            // Exact name + role: the wrapping link's raw
            // name contains the button text too.
            let target = state
                .layout_tree
                .boxes
                .iter()
                .find(|b| {
                    b.raw_name == target_name
                        && b.agent_id.is_some()
                        && (target_name == "Safe"
                            || b.role == Some(SemanticRole::Button))
                })
                .and_then(|b| b.agent_id)
                .expect("target agent id");
            let result = state
                .execute_action(
                    &mut stream,
                    state.epochs(),
                    AgentAction::Click {
                        node_id: target,
                        button: MouseButton::Left,
                    },
                )
                .await;
            assert!(
                matches!(result, Err(ActionError::NodeNotInteractive(_))),
                "{name}: must refuse, got {result:?}"
            );
            assert_eq!(state.doc.url, "https://example.test/", "{name}: document preserved");
            drop(state);
            let _ = std::fs::remove_dir_all(&shm_dir);
        }

        // Happy path: clean descendant click whose
        // handler prevents the default succeeds and
        // does not navigate; the sidecar names the
        // activation destination for the descendant.
        let (mut state, mut stream, shm_dir) = state_with_html(
            "link_descendant_clean",
            "<a href=\"/safe\"><button id=\"b\" type=\"button\" aria-label=\"Go\" style=\"width:160px;height:36px\">Go</button></a>\
             <script>document.getElementById('b').addEventListener('click', function(e) { e.preventDefault(); });</script>",
        )
        .await;
        let scripts = std::mem::take(&mut state.doc.scripts);
        for s in &scripts {
            state.js.eval_script(&mut state.doc, s).expect("script");
        }
        state.relayout_and_commit();
        let target = state
            .layout_tree
            .boxes
            .iter()
            .find(|b| b.raw_name == "Go" && b.role == Some(SemanticRole::Button))
            .and_then(|b| b.agent_id)
            .expect("button agent id");
        assert!(
            state
                .link_destinations()
                .iter()
                .any(|(id, href)| *id == target && href.as_untrusted_str() == "/safe"),
            "sidecar names activation destination for descendant: {:?}",
            state.link_destinations()
        );
        let outcome = state
            .execute_action(
                &mut stream,
                state.epochs(),
                AgentAction::Click {
                    node_id: target,
                    button: MouseButton::Left,
                },
            )
            .await
            .expect("prevented clean click succeeds");
        assert_eq!(outcome.navigation, NavigationOutcome::NotTriggered);
        assert_eq!(state.doc.url, "https://example.test/");
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn renderer_enter_descendant_ancestor_href_rewrite_refused() {
        use ipc_proto::messages::KeyboardKey;
        // ADR-0086: Enter on a button inside a link —
        // keydown or click handler rewriting the
        // ancestor anchor's href must refuse (the
        // focused node's own identity is unchanged,
        // so only the link recheck catches this).
        for (name, script) in [
            (
                "enter_descendant_keydown_rewrite",
                "document.getElementById('b').addEventListener('keydown', function() { document.getElementById('wrap').setAttribute('href', 'https://other.test/'); });",
            ),
            (
                "enter_descendant_click_rewrite",
                "document.getElementById('b').addEventListener('click', function() { document.getElementById('wrap').setAttribute('href', '/other'); });",
            ),
        ] {
            let html = format!(
                "<a id=\"wrap\" href=\"/safe\" aria-label=\"Wrap\" style=\"width:200px;height:44px\">\
                 <button id=\"b\" type=\"button\" aria-label=\"Go\" style=\"width:160px;height:36px\">Go</button></a>\
                 <script>{script}</script>"
            );
            let (mut state, mut stream, shm_dir) = state_with_html(name, &html).await;
            let scripts = std::mem::take(&mut state.doc.scripts);
            for s in &scripts {
                state.js.eval_script(&mut state.doc, s).expect("script");
            }
            state.relayout_and_commit();
            // Tab: link first, then the button inside it.
            press(&mut state, &mut stream, KeyboardKey::Tab)
                .await
                .expect("tab to link");
            press(&mut state, &mut stream, KeyboardKey::Tab)
                .await
                .expect("tab to button");
            let result = press(&mut state, &mut stream, KeyboardKey::Enter).await;
            assert!(
                matches!(result, Err(ActionError::NodeNotInteractive(_))),
                "{name}: Enter must refuse, got {result:?}"
            );
            assert_eq!(state.doc.url, "https://example.test/", "{name}: document preserved");
            drop(state);
            let _ = std::fs::remove_dir_all(&shm_dir);
        }
    }

    #[tokio::test]
    async fn renderer_human_click_href_rewrite_navigates_approver() {
        // ADR-0086 distinction: the human is the
        // approving principal, so a handler-rewritten
        // href navigates for a human takeover click
        // exactly as in a browser — no agent recheck.
        let (mut state, _stream, shm_dir) = state_with_html(
            "human_link_rewrite",
            "<a id=\"a\" href=\"/safe\" aria-label=\"Safe\" style=\"width:160px;height:36px\">Safe</a>\
             <script>document.getElementById('a').addEventListener('click', function() { this.setAttribute('href', '/human'); });</script>",
        )
        .await;
        let scripts = std::mem::take(&mut state.doc.scripts);
        for s in &scripts {
            state.js.eval_script(&mut state.doc, s).expect("script");
        }
        state.relayout_and_commit();
        let target = agent_id_named(&state, "Safe");
        assert!(
            matches!(
                state.human_pointer_click(target),
                HumanOutcome::Navigation(NavigationRequest::Get(ref href)) if href == "/human"
            ),
            "human click honours the rewritten href"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    // --- ADR-0088 SPA history (append-only) ---

    #[test]
    fn nav_history_same_document_push_replace_and_truncate() {
        let mut history = NavHistory::new();
        history.push("https://example.test/a".to_string());
        history.push_same_document(
            "https://example.test/b".to_string(),
            Some("{\"route\":\"b\"}".to_string()),
            Some("https://example.test".to_string()),
            (0.0, 120.0),
        );
        assert_eq!(history.len(), 3);
        assert_eq!(history.current(), "https://example.test/b");
        assert!(history.current_entry().same_document);
        assert_eq!(history.current_entry().scroll, (0.0, 120.0));
        // Replace swaps in place: length/cursor/group hold.
        let group = history.current_entry().document_group;
        history.replace_current(
            "https://example.test/b2".to_string(),
            Some("{\"route\":\"b2\"}".to_string()),
            Some("https://example.test".to_string()),
        );
        assert_eq!(history.len(), 3);
        assert_eq!(history.cursor(), 2);
        assert_eq!(history.current_entry().document_group, group);
        // Back to the chain base, then a new push truncates
        // the forward branch.
        assert_eq!(history.go_back(), Some("https://example.test/a"));
        assert!(history.current_entry().same_document);
        history.push_same_document("https://example.test/c".to_string(), None, None, (0.0, 0.0));
        assert_eq!(history.len(), 3);
        assert_eq!(history.go_forward(), None);
        assert_eq!(history.current(), "https://example.test/c");
        // A fetched navigation starts a fresh group and is
        // not marked same-document with its neighbour.
        history.push("https://example.test/d".to_string());
        assert!(!history.current_entry().same_document);
        assert_ne!(history.current_entry().document_group, group);
    }

    #[test]
    fn nav_history_cap_evicts_oldest_non_current() {
        let mut history = NavHistory::new();
        for i in 0..150 {
            history.push(format!("https://example.test/{i}"));
        }
        assert_eq!(history.len(), js_runtime::MAX_HISTORY_ENTRIES);
        assert_eq!(history.current(), "https://example.test/149");
        assert_eq!(history.cursor(), history.len() - 1);
        // The seed and early entries evicted; the oldest
        // survivor is bounded, never the current entry.
        assert_eq!(history.entries[0].url, "https://example.test/50");
    }

    #[test]
    fn nav_entry_state_is_owner_origin_isolated() {
        // Dot #120 loop1 P1: state minted on one origin
        // is invisible to every other origin (redirect
        // traversal/reload landing), and clearing on a
        // cross-origin landing removes it for good.
        let mut history = NavHistory::new();
        history.push("https://a.test/app".to_string());
        history.push_same_document(
            "https://a.test/route".to_string(),
            Some("{\"secret\":1}".to_string()),
            Some("https://a.test".to_string()),
            (0.0, 0.0),
        );
        let entry = history.current_entry();
        assert_eq!(
            entry.state_for("https://a.test/other").as_deref(),
            Some("{\"secret\":1}"),
            "owner origin reads its state"
        );
        assert_eq!(entry.state_for("https://b.test/landing"), None);
        assert_eq!(entry.state_for("https://a.test:8443/landing"), None);
        assert_eq!(entry.state_for("about:blank"), None);
        let cursor = history.cursor();
        history.entries[cursor].clear_state_unless_owner("https://b.test/landing");
        assert_eq!(history.current_entry().state, None);
        assert_eq!(history.current_entry().state_origin, None);
        assert_eq!(
            history.current_entry().state_for("https://a.test/route"),
            None
        );
    }

    #[tokio::test]
    async fn renderer_apply_pending_history_revalidates_origin() {
        let (mut state, _stream, shm_dir) = state_with_html(
            "spa_apply_revalidate",
            "<h1>SPA</h1><button id=\"go\" style=\"width:160px;height:36px\">Go</button>",
        )
        .await;
        // Simulate the landed document entry the fixture
        // helper bypassed, then sync JS to it.
        state.nav_history.push("https://example.test/".to_string());
        state.live_document_group = state.nav_history.current_entry().document_group;
        state.sync_js_history();
        state
            .js
            .eval_script(
                &mut state.doc,
                "history.pushState({route: 'two'}, '', '/two');",
            )
            .expect("pushState script");
        let epoch_before = state.epoch;
        let navigation_before = state.navigation_id;
        state.relayout_and_commit();
        assert_eq!(state.doc.url, "https://example.test/two");
        assert_eq!(state.nav_history.current(), "https://example.test/two");
        assert_eq!(
            state.nav_history.current_entry().state.as_deref(),
            Some("{\"route\":\"two\"}")
        );
        assert!(
            state.epoch.0 > epoch_before.0,
            "pushState commit advances DomEpoch (URL identity)"
        );
        assert_eq!(
            state.navigation_id, navigation_before,
            "same-document push keeps NavigationId"
        );
        // Renderer backstop: even if a request reaches the
        // queue naming a cross-origin URL (JS layer
        // bypassed), apply refuses it and resyncs.
        state
            .js
            .eval_script(&mut state.doc, "history.pushState(null, '', '/three');")
            .expect("second pushState");
        // Tamper with the queued request through a fresh
        // queue is not possible from here; instead verify
        // the origin predicate the apply path uses.
        assert!(!same_origin_http_url(
            &state.doc.url,
            "https://other.test/three"
        ));
        assert!(!same_origin_http_url(
            &state.doc.url,
            "https://user@example.test/three"
        ));
        assert!(same_origin_http_url(
            &state.doc.url,
            "https://example.test/three"
        ));
        state.apply_pending_history();
        assert_eq!(state.doc.url, "https://example.test/three");
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[test]
    fn fragment_only_matrix_fragment_variants() {
        assert!(fragment_only(
            "https://example.test/app",
            "https://example.test/app#sec"
        ));
        assert!(fragment_only(
            "https://example.test/app#one",
            "https://example.test/app#two"
        ));
        assert!(fragment_only(
            "https://example.test/app#one",
            "https://example.test/app"
        ));
        assert!(fragment_only(
            "https://example.test/app?x=1#one",
            "https://example.test/app?x=1#"
        ));
        assert!(!fragment_only(
            "https://example.test/app",
            "https://example.test/other#sec"
        ));
        assert!(!fragment_only(
            "https://example.test/app?x=1",
            "https://example.test/app?x=2#sec"
        ));
        assert!(!fragment_only(
            "https://example.test/app",
            "https://other.test/app#sec"
        ));
        // Dot #129 P2: identical URL, no fragment on
        // either side, is an ordinary link (fetch),
        // never a fragment no-op. Same hash and
        // clear-hash stay fragment navigations.
        assert!(!fragment_only(
            "https://example.test/app",
            "https://example.test/app"
        ));
        assert!(!fragment_only(
            "https://example.test/app?x=1",
            "https://example.test/app?x=1"
        ));
        assert!(fragment_only(
            "https://example.test/app#sec",
            "https://example.test/app#sec"
        ));
        assert!(fragment_only(
            "https://example.test/app#",
            "https://example.test/app"
        ));
        assert!(!fragment_only("about:blank", "about:blank#sec"));
        assert_eq!(
            fragment_of("https://example.test/app#"),
            Some(String::new())
        );
        assert_eq!(fragment_of("https://example.test/app"), None);
    }

    #[tokio::test]
    async fn renderer_fragment_scroll_lands_once_and_history_restores_scroll() {
        let (mut state, mut stream, shm_dir) = state_with_html(
            "fragment_scroll",
            "<div style='height:900px'></div><div id='café'>Target</div>\
             <div style='height:120px'></div><a id='legacy' name='old+name'>Legacy</a>\
             <div style='display:none'><p id='hidden'>Hidden</p></div>\
             <div style='height:1000px'></div>",
        )
        .await;
        state.nav_history.push(state.doc.url.clone());
        state.live_document_group = state.nav_history.current_entry().document_group;
        state.sync_js_history();
        let commit_script = |state: &mut RendererState, script| {
            let (dom, layout) = (state.epoch, state.layout_epoch);
            state.js.eval_script(&mut state.doc, script).unwrap();
            state.relayout_and_commit();
            assert_eq!(state.epoch, DomEpoch(dom.0 + 1));
            assert_eq!(state.layout_epoch, LayoutPaintEpoch(layout.0 + 1));
        };
        let target_y = |state: &RendererState, id| {
            let node = state.doc.get_element_by_id(id).unwrap();
            let tree = &state.layout_tree;
            let b = tree
                .boxes
                .iter()
                .find(|b| b.dom_node_id == Some(node))
                .unwrap();
            b.border_box.y
        };
        commit_script(&mut state, "location.hash = 'caf%C3%A9'");
        let landed = state.scroll_offset;
        let fragment_url = state.doc.url.clone();
        assert!(landed.1 > 0.0);
        assert!((landed.1 - target_y(&state, "café")).abs() < 0.5);
        assert_eq!(state.nav_history.current_entry().scroll, landed);

        state.scroll_offset.1 -= 50.0;
        let entries = state.nav_history.len();
        let dom = state.epoch;
        assert_eq!(
            state
                .navigate_request(&mut stream, NavigationRequest::Get("#caf%C3%A9".into()))
                .await,
            Some(DomEpoch(dom.0 + 1))
        );
        assert_eq!(state.scroll_offset, landed);
        assert_eq!(state.nav_history.len(), entries);

        state.scroll_offset.1 -= 75.0;
        let user_scroll = state.scroll_offset;
        let back_url = state.nav_history.peek_back_entry().unwrap().url.clone();
        state
            .traverse_history(
                &mut stream,
                HistoryDirection::Back,
                Some(back_url),
                true,
                None,
            )
            .await;
        assert_eq!(state.scroll_offset, (0.0, 0.0));
        state
            .traverse_history(
                &mut stream,
                HistoryDirection::Forward,
                Some(fragment_url),
                true,
                None,
            )
            .await;
        assert_eq!(
            state.scroll_offset, user_scroll,
            "restore entry scroll, not anchor alignment"
        );

        commit_script(&mut state, "location.hash = 'missing'");
        assert_eq!(state.scroll_offset, user_scroll);
        commit_script(&mut state, "location.hash = 'hidden'");
        assert_eq!(state.scroll_offset, user_scroll);
        commit_script(&mut state, "location.hash = 'old+name'");
        assert!((state.scroll_offset.1 - target_y(&state, "legacy")).abs() < 0.5);
        let legacy_scroll = state.scroll_offset;
        commit_script(&mut state, "history.pushState(null, '', '#caf%C3%A9')");
        assert_eq!(state.scroll_offset, legacy_scroll);
        commit_script(&mut state, "location.hash = '%54oP'");
        assert_eq!(state.scroll_offset, (0.0, 0.0));
        commit_script(&mut state, "location.hash = 'caf%C3%A9'");
        assert_eq!(state.scroll_offset, landed);
        commit_script(&mut state, "location.hash = ''");
        assert_eq!(state.scroll_offset, (0.0, 0.0));
        std::fs::remove_dir_all(shm_dir).unwrap();
    }

    #[tokio::test]
    async fn renderer_fragment_history_restores_container_scroll() {
        let (mut state, mut stream, shm_dir) = state_with_html(
            "fragment_container_scroll",
            "<div style='height:900px'></div>\
             <div id='pane' style='height:120px; overflow-y:auto'>\
             <div style='height:300px'></div><div id='target'>Target</div>\
             <div style='height:300px'></div></div><div style='height:900px'></div>",
        )
        .await;
        let start_url = state.doc.url.clone();
        state.nav_history.push(start_url.clone());
        state.live_document_group = state.nav_history.current_entry().document_group;
        state.sync_js_history();
        let pane_node = state.doc.get_element_by_id("pane").unwrap();
        let pane = state
            .layout_tree
            .boxes
            .iter()
            .find(|b| b.dom_node_id == Some(pane_node) && b.is_scroll_container())
            .unwrap()
            .agent_id
            .unwrap();
        assert_eq!(state.container_scroll.get(&pane), None);
        state
            .navigate_request(&mut stream, NavigationRequest::Get("#target".into()))
            .await
            .unwrap();
        let fragment_url = state.doc.url.clone();
        let revealed = state.container_scroll[&pane];
        let viewport = state.scroll_offset;
        assert!(revealed.1 > 0.0);
        assert!(viewport.1 > 0.0);
        assert_eq!(
            state
                .nav_history
                .current_entry()
                .container_scroll
                .get(&pane),
            Some(&revealed)
        );

        let user_offset = (0.0, 42.0);
        let base_offset = (0.0, 16.0);
        // An absent map entry is the initial zero offset.
        for (base, fragment) in [(None, revealed), (Some(base_offset), user_offset)] {
            state
                .traverse_history(
                    &mut stream,
                    HistoryDirection::Back,
                    Some(start_url.clone()),
                    true,
                    None,
                )
                .await;
            assert_eq!(state.container_scroll.get(&pane).copied(), base);
            assert_eq!(state.scroll_offset, (0.0, 0.0));
            // A scroll on the base entry must not affect the fragment entry.
            state.container_scroll.insert(pane, base_offset);
            state
                .traverse_history(
                    &mut stream,
                    HistoryDirection::Forward,
                    Some(fragment_url.clone()),
                    true,
                    None,
                )
                .await;
            assert_eq!(state.container_scroll.get(&pane), Some(&fragment));
            assert_eq!(state.scroll_offset, viewport);
            state.container_scroll.insert(pane, user_offset);
        }
        std::fs::remove_dir_all(shm_dir).unwrap();
    }

    #[test]
    fn fragment_decoder_keeps_invalid_escapes_and_replaces_invalid_utf8() {
        assert_eq!(decode_fragment("%FF+%4Z%"), "�+%4Z%");
    }

    #[tokio::test]
    async fn renderer_fragment_entry_preserves_state_and_dispatches_hashchange() {
        let (mut state, _stream, shm_dir) =
            state_with_html("fragment_apply", "<h1 id=\"status\">start</h1>").await;
        state
            .nav_history
            .push("https://example.test/app".to_string());
        state.live_document_group = state.nav_history.current_entry().document_group;
        state.sync_js_history();
        state
            .js
            .eval_script(
                &mut state.doc,
                "history.pushState({route: 'kept'}, '', '/route');                 window.addEventListener('hashchange', function(e) {                   document.getElementById('status').setText(                     'hash:' + e.oldURL + '>' + e.newURL + ':' + history.state.route);                 });",
            )
            .expect("push + listener script");
        state.relayout_and_commit();
        assert_eq!(state.doc.url, "https://example.test/route");
        let epoch_before = state.epoch;
        let navigation_before = state.navigation_id;
        let length_before = state.nav_history.len();
        state
            .js
            .eval_script(&mut state.doc, "location.hash = 'sec';")
            .expect("hash set script");
        state.relayout_and_commit();
        assert_eq!(state.doc.url, "https://example.test/route#sec");
        assert_eq!(state.nav_history.len(), length_before + 1);
        assert_eq!(
            state.nav_history.current_entry().state.as_deref(),
            Some("{\"route\":\"kept\"}"),
            "fragment entry preserves state"
        );
        assert_eq!(
            state
                .nav_history
                .current_entry()
                .state_for("https://example.test/route#sec")
                .as_deref(),
            Some("{\"route\":\"kept\"}"),
            "fragment entry preserves state owner origin"
        );
        let status = state.doc.get_element_by_id("status").expect("status node");
        assert_eq!(
            state.doc.inner_text(status),
            "hash:https://example.test/route>https://example.test/route#sec:kept"
        );
        assert_eq!(state.epoch.0, epoch_before.0 + 1, "one DomEpoch advance");
        assert_eq!(state.navigation_id, navigation_before);
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }

    #[tokio::test]
    async fn traversal_push_precedes_reply_on_wire() {
        // Dot #129 P2 regression: the traversal push
        // must be on the wire BEFORE the RPC reply for
        // the message that queued it, deterministically
        // (duplex stream, no scheduling involved), so
        // the shell reader enqueues it before resolving
        // the reply the owner pumps on.
        let (mut state, _stream, shm_dir) =
            state_with_html("traversal_order", "<html><body><p>x</p></body></html>").await;
        state
            .js
            .eval_script(&mut state.doc, "history.back()")
            .expect("queue back");
        let (mut writer, mut reader) = tokio::io::duplex(64 * 1024);
        state
            .write_reply(
                &mut writer,
                IpcEnvelope {
                    tab_id: TabId(1),
                    request_id: Some(RequestId(7)),
                    payload: RendererToShell::NavigationFailed,
                },
            )
            .await
            .expect("write reply");
        let first: IpcEnvelope<RendererToShell> =
            read_frame(&mut reader).await.expect("first frame");
        assert_eq!(first.request_id, None, "push first, no request id");
        assert!(
            matches!(
                first.payload,
                RendererToShell::PageHistoryTraversalRequested {
                    direction: HistoryDirection::Back,
                    ..
                }
            ),
            "first frame is the traversal push: {:?}",
            first.payload
        );
        let second: IpcEnvelope<RendererToShell> =
            read_frame(&mut reader).await.expect("second frame");
        assert_eq!(second.request_id, Some(RequestId(7)));
        assert!(matches!(second.payload, RendererToShell::NavigationFailed));
        let _ = std::fs::remove_dir_all(shm_dir);
    }

    #[tokio::test]
    async fn renderer_hashchange_settle_loop_caps_ping_pong() {
        let (mut state, _stream, shm_dir) =
            state_with_html("fragment_settle", "<h1 id=\"status\">start</h1>").await;
        state
            .nav_history
            .push("https://example.test/app".to_string());
        state.doc.url = "https://example.test/app".to_string();
        state.live_document_group = state.nav_history.current_entry().document_group;
        state.sync_js_history();
        // Every hashchange flips the fragment: the settle
        // loop must stop after 4 rounds, drop the excess,
        // and resync the mirror to the committed entry.
        state
            .js
            .eval_script(
                &mut state.doc,
                "var flips = 0;                 window.addEventListener('hashchange', function(e) {                   flips += 1;                   document.getElementById('status').setText('flips:' + flips);                   location.hash = (location.hash === '#a') ? 'b' : 'a';                 });                 location.hash = 'a';",
            )
            .expect("ping-pong script");
        let length_before = state.nav_history.len();
        state.relayout_and_commit();
        let status = state.doc.get_element_by_id("status").expect("status node");
        assert_eq!(
            state.doc.inner_text(status),
            "flips:4",
            "exactly 4 settle rounds dispatch hashchange"
        );
        assert_eq!(
            state.nav_history.len(),
            length_before + 4,
            "initial set + 3 handler sets commit; the 4th handler set is excess"
        );
        assert_eq!(state.doc.url, "https://example.test/app#b");
        // Mirror resynced: a fresh hash set reads the
        // committed fragment, not the dropped excess.
        state
            .js
            .eval_script(
                &mut state.doc,
                "document.getElementById('status').setText(location.href);",
            )
            .expect("mirror read");
        assert_eq!(state.doc.inner_text(status), "https://example.test/app#b");
        drop(state);
        let _ = std::fs::remove_dir_all(&shm_dir);
    }
}
