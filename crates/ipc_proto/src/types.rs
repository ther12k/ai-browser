use serde::{Deserialize, Serialize};

/// Unique identifier for a sandboxed tab process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct TabId(pub u64);

/// Correlates async shell requests with renderer responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct RequestId(pub u64);

/// Stable handle assigned by `dom_css` to an interactive or meaningful node.
/// Monotonically allocated per document; never reused within the same navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct AgentNodeId(pub u32);

/// Incremented on every DOM mutation affecting interactive nodes
/// (navigation, script/action/human-input mutation). Pure paint
/// changes — scroll, resize, reflow — do NOT advance it; they
/// advance [`LayoutPaintEpoch`] instead (ADR-0070). Used for
/// optimistic concurrency checks when executing AI actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct DomEpoch(pub u64);

/// Incremented on every layout/paint commit: scroll (document
/// or scroll container), viewport resize, and any reflow,
/// including the relayout that follows a DOM mutation. An
/// action observed at one layout epoch must never dispatch
/// against another, even when the DOM itself is unchanged —
/// the click point, clip, and occlusion the agent saw may all
/// have moved (ADR-0070). `LayoutPaintEpoch(0)` is the
/// epoch-less default of a bare layout; a live renderer starts
/// at 1, so a legacy caller that cannot name a layout epoch
/// fails closed at dispatch instead of guessing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct LayoutPaintEpoch(pub u64);

/// Identity of one committed navigation (ADR-0075).
/// Incremented on every navigation commit, including a
/// reload or traversal to the same URL: agent node ids are
/// only meaningful within one navigation, so a diff or
/// observation from a previous navigation must never be
/// presented as a delta of the current document, even when
/// URL and epoch values happen to line up. Rides beside
/// the pinned snapshot/epoch shapes in IPC variants.
/// `NavigationId(0)` is the unknown/legacy value and never
/// matches a live renderer navigation (which starts at 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct NavigationId(pub u64);

/// Hard cap on an encoded
/// `application/x-www-form-urlencoded` POST body
/// (ADR-0085), shared by every layer that must agree
/// on it: `dom_css` builds the body, `ai_bridge`
/// policy hard-denies over-cap submissions before
/// IPC, the renderer re-checks the exact submitted
/// identity, and the net client refuses to send an
/// over-cap body even if every earlier layer was
/// bypassed. 64 KiB is far above a controlled form
/// payload and far below a bulk-exfiltration channel.
pub const MAX_FORM_POST_BODY_BYTES: usize = 64 * 1024;

/// The epoch pair one observation was taken at. Agent actions
/// and captures name both halves; policy and the renderer
/// verify both, so a scroll/resize/reflow without a DOM
/// mutation still invalidates a stale action snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SnapshotEpochs {
    pub dom: DomEpoch,
    pub layout: LayoutPaintEpoch,
}

/// A semantic snapshot plus the layout/paint epoch it was
/// extracted at. The layout epoch rides beside the snapshot
/// rather than inside it: `SemanticSnapshot` keeps its exact
/// established shape (the append-only redteam suite builds it
/// literally), while every live observation still carries the
/// pair an action must name.
///
/// `readonly_nodes` rides beside the snapshot for the same
/// reason (ADR-0073): `SemanticNode` keeps its pinned shape,
/// while policy still hard-denies `TypeText` into a readonly
/// input/textarea before IPC and the framer can mark the
/// node readonly for the model. Ids only — no page text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservedSnapshot {
    pub snapshot: SemanticSnapshot,
    pub layout_epoch: LayoutPaintEpoch,
    /// True only when `snapshot`'s nodes/geometry were extracted
    /// at exactly this epoch pair. An epoch-advance notification
    /// without a fresh tree publishes `false` with cleared
    /// content (Dot P2-01 on PR #86): stale nodes must never be
    /// relabeled with a newer epoch. Policy hard-denies actions
    /// and captures against invalidated content.
    pub content_valid: bool,
    /// Agent ids of readonly `input`/`textarea` nodes in
    /// `snapshot`, in document order.
    pub readonly_nodes: Vec<AgentNodeId>,
    /// Form destinations by submitting node
    /// (ADR-0082/0085), in document order: submit
    /// controls and implicit-submission text inputs
    /// inside a form with an `action`, mirroring the
    /// exact destination `js_runtime` submits to.
    /// For GET that is the FINAL submission URL,
    /// encoded fields included (Dot #107 loop1 P2);
    /// for POST it is the bare `action` (fields ride
    /// the body, sized in `form_post_bodies`). A
    /// policy-only sidecar like `readonly_nodes` —
    /// tainted, carried WHOLE (the destination gate
    /// must measure the full query, never a truncated
    /// prefix), gated (blocked/restricted/
    /// cross-origin) before IPC, never framed for
    /// the model. Unsupported-enctype POST forms and
    /// action-less forms contribute no entry: they
    /// never submit.
    #[serde(default)]
    pub form_actions: Vec<(AgentNodeId, TaintedText)>,
    /// Encoded POST body length by submitting node
    /// (ADR-0085), in document order: present exactly
    /// for the `form_actions` entries whose form
    /// submits as POST. Length only — field values
    /// never cross to the shell. Policy hard-denies
    /// a body over `MAX_FORM_POST_BODY_BYTES` and
    /// confirms a cross-origin body over the
    /// unconfirmed limit as suspected form-data
    /// exfiltration, before IPC.
    #[serde(default)]
    pub form_post_bodies: Vec<(AgentNodeId, usize)>,
    /// Encoded length of the node's OWN submitted
    /// value by submitting node (Dot #114 loop1
    /// P2), present for POST `form_actions` entries
    /// whose node contributes a data-set entry.
    /// `TypeText`+Enter replaces (clear-first) or
    /// extends (append) exactly this many encoded
    /// bytes, so policy sizes the final body
    /// exactly — field names, separators, and other
    /// fields included via `form_post_bodies` —
    /// instead of bounding by the typed text alone.
    /// Length only, policy-only, never framed.
    #[serde(default)]
    pub form_post_field_lens: Vec<(AgentNodeId, usize)>,
    /// Full link destinations by node (Dot #107 loop1
    /// P2), in document order. The snapshot `href` is
    /// 512-char-truncated for the model, but the
    /// renderer navigates to the whole attribute — a
    /// long path could push a cross-origin exfiltration
    /// query past the truncation and out of policy's
    /// sight. Policy-only sidecar like `form_actions`:
    /// tainted, whole, never framed for the model.
    #[serde(default)]
    pub link_destinations: Vec<(AgentNodeId, TaintedText)>,
}

impl ObservedSnapshot {
    pub fn epochs(&self) -> SnapshotEpochs {
        SnapshotEpochs {
            dom: self.snapshot.epoch,
            layout: self.layout_epoch,
        }
    }
}

/// One observation envelope (ADR-0075, Dot P2-01 on
/// PR #93): the snapshot and the navigation identity it
/// was extracted under, taken from the SAME renderer
/// response. Callers must never pair a snapshot with a
/// navigation id re-read afterwards — a same-URL reload
/// landing between the two reads would bind the old
/// document's nodes to the new navigation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationEnvelope {
    pub observed: ObservedSnapshot,
    pub navigation_id: NavigationId,
}

impl std::ops::Deref for ObservationEnvelope {
    type Target = ObservedSnapshot;
    fn deref(&self) -> &ObservedSnapshot {
        &self.observed
    }
}

impl std::ops::Deref for ObservedSnapshot {
    type Target = SemanticSnapshot;

    fn deref(&self) -> &SemanticSnapshot {
        &self.snapshot
    }
}

/// Marker newtype for text extracted from untrusted web content.
/// `ai_bridge` must serialize this only inside explicit untrusted-data delimiters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaintedText(String);

impl TaintedText {
    pub fn from_untrusted(raw: String) -> Self {
        // Strip zero-width, bidi override, and Unicode Tag control chars before crossing IPC.
        let cleaned = raw
            .chars()
            .filter(|c| {
                !matches!(
                    *c,
                    '\u{200B}'..='\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{FEFF}'
                        | '\u{E0000}'..='\u{E007F}'
                )
            })
            .collect();
        Self(cleaned)
    }

    pub fn as_untrusted_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VisibilityState {
    Visible,
    PartiallyOccluded,
    FullyOccluded,
    Offscreen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SemanticRole {
    Document,
    Navigation,
    Dialog,
    Heading { level: u8 },
    Button,
    Link,
    TextInput { is_password: bool },
    TextArea,
    Checkbox,
    Radio,
    Select,
    Image,
    Canvas,
    Text,
    GenericInteractive,
}

/// Compact, token-efficient projection of a single DOM + layout node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticNode {
    pub id: AgentNodeId,
    pub parent: Option<AgentNodeId>,
    pub role: SemanticRole,
    pub name: TaintedText,
    pub value: Option<TaintedText>,
    pub href: Option<TaintedText>,
    pub bounds: Rect,
    pub visibility: VisibilityState,
    pub interactive: bool,
    pub disabled: bool,
    pub focused: bool,
    pub checked: Option<bool>,
    /// Occlusion-aware actionability at the snapshot epoch
    /// (PR4): true only when a deterministic click point
    /// exists whose topmost hit is this node or a
    /// descendant. Non-interactive nodes are always false.
    /// Policy hard-denies Click/TypeText/SelectOption/
    /// Focus on a non-actionable node; the renderer
    /// re-checks at dispatch regardless.
    pub actionable: bool,
    /// The box blocking this node's centre point, as an
    /// id only — never a name or any page text, which
    /// would bypass `TaintedText`/`NonceFramer`. `None`
    /// when actionable, when the blocker is a plain
    /// element with no agent id (an overlay div), or when
    /// the node is refused for a non-occlusion reason.
    pub occluded_by: Option<AgentNodeId>,
}

/// Full pruned tree emitted by `layout` alongside the GPU display list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticSnapshot {
    pub epoch: DomEpoch,
    pub url: String,
    pub title: TaintedText,
    pub viewport: Rect,
    pub scroll_offset: (f32, f32),
    pub nodes: Vec<SemanticNode>,
    /// Signals `ai_bridge` that vision fallback (Set-of-Mark capture) may be needed.
    pub has_opaque_canvas_or_webgl: bool,
}

/// Delta payload returned by `DiffSemanticTree` to minimize LLM token churn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticDiff {
    pub base_epoch: DomEpoch,
    pub new_epoch: DomEpoch,
    pub added: Vec<SemanticNode>,
    pub updated: Vec<SemanticNode>,
    pub removed: Vec<AgentNodeId>,
}

/// Cap on origins one frame provenance may name (ADR-0072).
/// A frame naming more is refused whole, never truncated:
/// a truncated origin set could hide the cross-origin
/// subresource the set exists to expose.
pub const MAX_FRAME_ORIGINS: usize = 16;

/// Cap on redacted regions one frame provenance may name
/// (ADR-0072). Over the cap the capture is refused, never
/// partially redacted.
pub const MAX_REDACTED_REGIONS: usize = 256;

/// Cap on one serialized origin's length. A real
/// `scheme://host[:port]` origin is far shorter; anything
/// longer is not an origin the renderer produced.
pub const MAX_ORIGIN_LEN: usize = 512;

/// Cap on one capture viewport dimension (CSS px),
/// matching the request-side policy/raster bound. A
/// provenance naming a larger viewport was not produced
/// by a gated capture and is refused on receipt, so the
/// redaction-area gate never runs on forged geometry.
pub const MAX_CAPTURE_VIEWPORT_DIM: u32 = 4096;

/// Coarse redaction-mask disclosure policy (ADR-0077):
/// a redacted region may reveal its position only on
/// this origin grid (CSS px), its width only in whole
/// [`REDACTION_WIDTH_BUCKET_PX`] buckets, and its height
/// only in whole grid rows — with a viewport-edge clip
/// exception (a mask cut by the viewport edge ends at
/// the edge, which reveals the viewport, not the
/// secret). Single source of truth: `layout::redaction`
/// quantizes to it and [`FrameProvenance::validate`]
/// refuses any finer geometry on receipt, so a forged
/// or version-skewed provenance cannot smuggle exact
/// hidden-element geometry past the policy gate.
pub const REDACTION_GRID_PX: u32 = 64;

/// Width bucket of the coarse disclosure policy
/// (ADR-0077): mask widths are multiples of this, so
/// inline/automatic secret length is visible only in
/// 256px steps.
pub const REDACTION_WIDTH_BUCKET_PX: u32 = 256;

/// One origin a captured frame's content came from
/// (ADR-0072). `Tuple` is the ASCII serialization of a
/// `url::Url::origin()` for http/https documents
/// (`scheme://host[:port]`, no path/query/userinfo);
/// `Opaque` is the explicit marker for documents without
/// a tuple origin (`about:blank` and friends), never the
/// string `"null"` smuggled through as a host. Origin
/// strings come from URLs, not page text, and are still
/// charset/length validated on receipt
/// ([`FrameProvenance::validate`]). Host-side metadata:
/// origins never enter the LLM context.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum FrameOrigin {
    Tuple(String),
    Opaque,
}

impl FrameOrigin {
    /// The frame origin of a document/snapshot URL: the
    /// one canonical URL-normalization path (ADR-0077).
    /// Tuple origin (ASCII serialization, default port
    /// omitted, host lowercased, userinfo dropped) for
    /// http/https, explicit `Opaque` for anything else
    /// (`about:blank`, unparseable). Renderer provenance,
    /// policy snapshot-origin comparison, and the
    /// headless allow-list all compute origins here so
    /// the spellings can never drift apart.
    pub fn of_url(url: &str) -> Self {
        match url::Url::parse(url) {
            Ok(parsed) if matches!(parsed.scheme(), "http" | "https") => {
                FrameOrigin::Tuple(parsed.origin().ascii_serialization())
            }
            _ => FrameOrigin::Opaque,
        }
    }

    /// The serialized origin, or `None` for opaque. Policy
    /// compares this against its allow/block/task sets,
    /// which hold the same ASCII serialization.
    pub fn as_serialized(&self) -> Option<&str> {
        match self {
            FrameOrigin::Tuple(origin) => Some(origin),
            FrameOrigin::Opaque => None,
        }
    }
}

/// The origins one frame's content came from: sorted,
/// deduplicated, capped at [`MAX_FRAME_ORIGINS`]
/// (ADR-0072). The renderer loads no subresources today,
/// so a live set holds exactly the primary origin; the
/// set (and the cross-origin flag below) is the contract
/// a future subresource loader must fill, and validation
/// already refuses unsorted/over-cap/forged sets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginSet {
    pub origins: Vec<FrameOrigin>,
}

impl OriginSet {
    /// Build a canonical set from raw origins: sorted and
    /// deduplicated. The cap is *not* applied here —
    /// over-cap sets must surface as an explicit capture
    /// error, so callers check [`MAX_FRAME_ORIGINS`]
    /// against the result instead of truncating.
    pub fn canonical(mut origins: Vec<FrameOrigin>) -> Self {
        origins.sort();
        origins.dedup();
        Self { origins }
    }
}

/// What the taint gate suppressed or redacted in one
/// captured frame (ADR-0072). Manual bitflags, no new
/// dependency. This is the provenance metadata that may
/// reach the LLM: flag names and counts only, never
/// rects, origins, or page text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct TaintFlags(pub u32);

impl TaintFlags {
    pub const NONE: Self = Self(0);
    /// Text rejected as CSS-hidden (`display:none`,
    /// `visibility:hidden`, `hidden`), low-opacity, or
    /// micro-font was suppressed.
    pub const HIDDEN_TEXT_SUPPRESSED: Self = Self(1 << 0);
    /// Text whose contrast against its background is
    /// below the honesty floor was suppressed.
    pub const CAMOUFLAGED_TEXT_SUPPRESSED: Self = Self(1 << 1);
    /// The document contains a password field. Its region
    /// is redacted when it intersects the viewport; the
    /// value never paints (fixed dots, then redaction).
    pub const PASSWORD_FIELD_PRESENT: Self = Self(1 << 2);
    /// At least one region was painted over with the
    /// opaque redaction fill. Set exactly when
    /// `redacted_regions` is non-empty.
    pub const REGION_REDACTED: Self = Self(1 << 3);
    /// A subresource origin differs from the primary
    /// origin. No subresource loader exists yet, so the
    /// renderer never sets this today; validation keeps
    /// the flag consistent with the origin set either way.
    pub const CROSS_ORIGIN_SUBRESOURCE: Self = Self(1 << 4);
    /// `aria-hidden` content was suppressed/redacted.
    pub const ARIA_HIDDEN_SUPPRESSED: Self = Self(1 << 5);

    const KNOWN: u32 = Self::HIDDEN_TEXT_SUPPRESSED.0
        | Self::CAMOUFLAGED_TEXT_SUPPRESSED.0
        | Self::PASSWORD_FIELD_PRESENT.0
        | Self::REGION_REDACTED.0
        | Self::CROSS_ORIGIN_SUBRESOURCE.0
        | Self::ARIA_HIDDEN_SUPPRESSED.0;

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// True when no bit outside the defined flags is set.
    /// An unknown bit means a forged or version-skewed
    /// provenance and fails validation closed.
    pub fn has_only_known_bits(self) -> bool {
        self.0 & !Self::KNOWN == 0
    }

    /// Stable flag names, in bit order — the LLM-facing
    /// form of the flags (names + counts, nothing else).
    pub fn names(self) -> Vec<&'static str> {
        [
            (Self::HIDDEN_TEXT_SUPPRESSED, "hidden_text_suppressed"),
            (
                Self::CAMOUFLAGED_TEXT_SUPPRESSED,
                "camouflaged_text_suppressed",
            ),
            (Self::PASSWORD_FIELD_PRESENT, "password_field_present"),
            (Self::REGION_REDACTED, "region_redacted"),
            (Self::CROSS_ORIGIN_SUBRESOURCE, "cross_origin_subresource"),
            (Self::ARIA_HIDDEN_SUPPRESSED, "aria_hidden_suppressed"),
        ]
        .into_iter()
        .filter(|(flag, _)| self.contains(*flag))
        .map(|(_, name)| name)
        .collect()
    }
}

impl std::ops::BitOr for TaintFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for TaintFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Why a [`FrameProvenance`] is inconsistent and must be
/// hard-denied (ADR-0072). Enum only, no strings: the
/// reason itself is safe to surface anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProvenanceError {
    /// Origin set is empty; every document has at least
    /// an opaque origin.
    EmptyOriginSet,
    /// More than [`MAX_FRAME_ORIGINS`] origins.
    TooManyOrigins,
    /// Origins are not sorted/deduplicated.
    OriginSetNotCanonical,
    /// A tuple origin is not a well-formed
    /// `http(s)://host[:port]` ASCII serialization.
    MalformedOrigin,
    /// The primary origin is not a member of the set.
    PrimaryOriginNotInSet,
    /// More than [`MAX_REDACTED_REGIONS`] regions.
    TooManyRegions,
    /// A region is non-finite, non-integer, empty, or
    /// outside the capture viewport.
    RegionOutOfBounds,
    /// A region is finer than the coarse disclosure
    /// policy (ADR-0077): origin off the 64px grid,
    /// width not a whole 256px bucket, or height not a
    /// whole 64px row (viewport-edge clips excepted).
    RegionNotCoarse,
    /// Regions are not in canonical order, or overlap
    /// (the renderer merges overlaps, so either means
    /// the list was not produced by the redactor).
    RegionsNotCanonical,
    /// Unknown flag bits are set.
    UnknownTaintFlags,
    /// `REGION_REDACTED` disagrees with whether the
    /// region list is empty.
    RedactionFlagMismatch,
    /// `CROSS_ORIGIN_SUBRESOURCE` disagrees with whether
    /// the set holds an origin other than the primary.
    CrossOriginFlagMismatch,
    /// Viewport dimensions are zero.
    EmptyViewport,
    /// A viewport dimension exceeds
    /// [`MAX_CAPTURE_VIEWPORT_DIM`].
    ViewportTooLarge,
}

impl std::fmt::Display for ProvenanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self {
            ProvenanceError::EmptyOriginSet => "origin set is empty",
            ProvenanceError::TooManyOrigins => "origin set exceeds the cap",
            ProvenanceError::OriginSetNotCanonical => "origin set is not sorted/deduplicated",
            ProvenanceError::MalformedOrigin => "origin is not a serialized http(s) origin",
            ProvenanceError::PrimaryOriginNotInSet => "primary origin not in origin set",
            ProvenanceError::TooManyRegions => "redacted regions exceed the cap",
            ProvenanceError::RegionOutOfBounds => "redacted region outside the viewport",
            ProvenanceError::RegionNotCoarse => "redacted region finer than coarse mask policy",
            ProvenanceError::RegionsNotCanonical => "redacted regions not merged/sorted",
            ProvenanceError::UnknownTaintFlags => "unknown taint flag bits",
            ProvenanceError::RedactionFlagMismatch => "redaction flag disagrees with regions",
            ProvenanceError::CrossOriginFlagMismatch => {
                "cross-origin flag disagrees with origin set"
            }
            ProvenanceError::EmptyViewport => "capture viewport is empty",
            ProvenanceError::ViewportTooLarge => "capture viewport exceeds the cap",
        };
        f.write_str(reason)
    }
}

impl std::error::Error for ProvenanceError {}

/// Provenance of one captured frame (ADR-0072): the epoch
/// pair it was captured at, where its content came from,
/// what the taint gate suppressed, and which viewport
/// regions were redacted before rasterization. Carries no
/// page text. `redacted_regions` and `origin_set` are
/// host-only metadata (a rect leaks the position/size of
/// hidden content; an origin leaks navigation targets) —
/// only [`TaintFlags::names`] and counts may reach the
/// LLM. The renderer computes provenance and PNG from
/// the same layout tree; the hash still covers only the
/// PNG, so provenance is consistency- and policy-checked,
/// not cryptographically bound to the pixels (the
/// renderer produces both either way).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameProvenance {
    pub dom_epoch: DomEpoch,
    pub layout_paint_epoch: LayoutPaintEpoch,
    /// Origin of the document itself; always a member of
    /// `origin_set`. Policy allow/deny keys on this.
    pub primary_origin: FrameOrigin,
    pub origin_set: OriginSet,
    pub taint_flags: TaintFlags,
    /// Viewport-space (CSS px) redacted regions:
    /// integer-snapped outward, clipped to the viewport,
    /// overlap-merged, canonically sorted by
    /// `(y, x, height, width)`. Deterministic: same layout
    /// tree + viewport + scroll → same list → same PNG.
    pub redacted_regions: Vec<Rect>,
    /// Capture viewport the regions are expressed in
    /// (CSS px, before raster scale), so the provenance
    /// validates standalone.
    pub viewport_width: u32,
    pub viewport_height: u32,
}

impl FrameProvenance {
    /// Total redacted area in CSS px². Regions are
    /// validated non-overlapping, so the sum is exact.
    pub fn redacted_area_px(&self) -> u64 {
        // Saturating throughout: this may run on an
        // unvalidated (forged) provenance, and an
        // overflowing area must read as huge, never wrap
        // under the policy area gate.
        self.redacted_regions.iter().fold(0u64, |acc, r| {
            let w = if r.width.is_finite() && r.width > 0.0 {
                r.width as u64
            } else if r.width > 0.0 {
                u64::MAX
            } else {
                0
            };
            let h = if r.height.is_finite() && r.height > 0.0 {
                r.height as u64
            } else if r.height > 0.0 {
                u64::MAX
            } else {
                0
            };
            acc.saturating_add(w.saturating_mul(h))
        })
    }

    /// Fail-closed consistency check (ADR-0072): caps,
    /// canonical origin set, well-formed origins, primary
    /// membership, integer in-viewport merged/sorted
    /// regions, and flag/list agreement. Anything the
    /// renderer could not have produced is refused.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        if self.viewport_width == 0 || self.viewport_height == 0 {
            return Err(ProvenanceError::EmptyViewport);
        }
        if self.viewport_width > MAX_CAPTURE_VIEWPORT_DIM
            || self.viewport_height > MAX_CAPTURE_VIEWPORT_DIM
        {
            return Err(ProvenanceError::ViewportTooLarge);
        }
        let origins = &self.origin_set.origins;
        if origins.is_empty() {
            return Err(ProvenanceError::EmptyOriginSet);
        }
        if origins.len() > MAX_FRAME_ORIGINS {
            return Err(ProvenanceError::TooManyOrigins);
        }
        if origins.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(ProvenanceError::OriginSetNotCanonical);
        }
        for origin in origins {
            if let FrameOrigin::Tuple(serialized) = origin {
                if !is_serialized_http_origin(serialized) {
                    return Err(ProvenanceError::MalformedOrigin);
                }
            }
        }
        if !origins.contains(&self.primary_origin) {
            return Err(ProvenanceError::PrimaryOriginNotInSet);
        }
        if self.redacted_regions.len() > MAX_REDACTED_REGIONS {
            return Err(ProvenanceError::TooManyRegions);
        }
        let (vw, vh) = (self.viewport_width as f32, self.viewport_height as f32);
        for region in &self.redacted_regions {
            let integer = [region.x, region.y, region.width, region.height]
                .iter()
                .all(|v| v.is_finite() && v.fract() == 0.0);
            if !integer
                || region.x < 0.0
                || region.y < 0.0
                || region.width <= 0.0
                || region.height <= 0.0
                || region.x + region.width > vw
                || region.y + region.height > vh
            {
                return Err(ProvenanceError::RegionOutOfBounds);
            }
        }
        // Coarse disclosure policy (ADR-0077), enforced
        // on receipt: integer geometry is not enough —
        // a region tracing exact hidden-element geometry
        // was not produced by the redactor and is
        // refused, however consistent the rest is.
        for region in &self.redacted_regions {
            let (x, y, w, h) = (
                region.x as u32,
                region.y as u32,
                region.width as u32,
                region.height as u32,
            );
            let coarse = x % REDACTION_GRID_PX == 0
                && y % REDACTION_GRID_PX == 0
                && (w % REDACTION_WIDTH_BUCKET_PX == 0 || x + w == self.viewport_width)
                && (h % REDACTION_GRID_PX == 0 || y + h == self.viewport_height);
            if !coarse {
                return Err(ProvenanceError::RegionNotCoarse);
            }
        }
        let key = |r: &Rect| (r.y, r.x, r.height, r.width);
        if self
            .redacted_regions
            .windows(2)
            .any(|pair| key(&pair[0]) >= key(&pair[1]))
        {
            return Err(ProvenanceError::RegionsNotCanonical);
        }
        for (i, a) in self.redacted_regions.iter().enumerate() {
            for b in &self.redacted_regions[i + 1..] {
                let overlaps = a.x < b.x + b.width
                    && b.x < a.x + a.width
                    && a.y < b.y + b.height
                    && b.y < a.y + a.height;
                if overlaps {
                    return Err(ProvenanceError::RegionsNotCanonical);
                }
            }
        }
        if !self.taint_flags.has_only_known_bits() {
            return Err(ProvenanceError::UnknownTaintFlags);
        }
        if self.taint_flags.contains(TaintFlags::REGION_REDACTED)
            != !self.redacted_regions.is_empty()
        {
            return Err(ProvenanceError::RedactionFlagMismatch);
        }
        let has_cross_origin = origins.iter().any(|o| *o != self.primary_origin);
        if self
            .taint_flags
            .contains(TaintFlags::CROSS_ORIGIN_SUBRESOURCE)
            != has_cross_origin
        {
            return Err(ProvenanceError::CrossOriginFlagMismatch);
        }
        Ok(())
    }
}

/// Canonical-serialization check for a deserialized
/// tuple origin (ADR-0079): the string must round-trip
/// through the one normalization path unchanged. A
/// hand-rolled shape check cannot know every spelling
/// `url` canonicalizes away (default port, host case,
/// numeric-IP forms like `127.000.0.1` / `0x7f.1`,
/// IDNA), and any second spelling
/// of one origin would compare unequal at the policy
/// gate — so receipt requires exact equality with
/// [`FrameOrigin::of_url`]'s output, plus the length cap.
fn is_serialized_http_origin(origin: &str) -> bool {
    !origin.is_empty()
        && origin.len() <= MAX_ORIGIN_LEN
        && origin.is_ascii()
        && FrameOrigin::of_url(origin).as_serialized() == Some(origin)
}

/// Reference to a shared-memory RGBA buffer so pixel frames never block the IPC pipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShmFrameDescriptor {
    pub shm_key: String,
    pub width: u32,
    pub height: u32,
    pub byte_len: usize,
    pub stride: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provenance() -> FrameProvenance {
        let primary = FrameOrigin::Tuple("https://bank.example".to_string());
        FrameProvenance {
            dom_epoch: DomEpoch(3),
            layout_paint_epoch: LayoutPaintEpoch(5),
            origin_set: OriginSet::canonical(vec![primary.clone()]),
            primary_origin: primary,
            taint_flags: TaintFlags::HIDDEN_TEXT_SUPPRESSED | TaintFlags::REGION_REDACTED,
            redacted_regions: vec![Rect {
                x: 64.0,
                y: 64.0,
                width: 256.0,
                height: 64.0,
            }],
            viewport_width: 800,
            viewport_height: 600,
        }
    }

    #[test]
    fn provenance_valid_round_trips_postcard() {
        let prov = provenance();
        assert_eq!(prov.validate(), Ok(()));
        assert_eq!(prov.redacted_area_px(), 256 * 64);
        let bytes = postcard::to_allocvec(&prov).expect("serialize");
        let back: FrameProvenance = postcard::from_bytes(&bytes).expect("deserialize");
        assert_eq!(back, prov);
        assert_eq!(
            prov.taint_flags.names(),
            vec!["hidden_text_suppressed", "region_redacted"]
        );
    }

    #[test]
    fn provenance_clean_frame_validates() {
        let mut prov = provenance();
        prov.taint_flags = TaintFlags::NONE;
        prov.redacted_regions.clear();
        assert_eq!(prov.validate(), Ok(()));
        // Opaque (about:blank) primary with no tuple origin.
        prov.primary_origin = FrameOrigin::Opaque;
        prov.origin_set = OriginSet::canonical(vec![FrameOrigin::Opaque]);
        assert_eq!(prov.validate(), Ok(()));
    }

    #[test]
    fn provenance_inconsistencies_are_refused() {
        let mut prov = provenance();
        prov.origin_set.origins.clear();
        assert_eq!(prov.validate(), Err(ProvenanceError::EmptyOriginSet));

        let mut prov = provenance();
        prov.origin_set = OriginSet {
            origins: vec![
                FrameOrigin::Tuple("https://b.example".into()),
                FrameOrigin::Tuple("https://a.example".into()),
            ],
        };
        prov.primary_origin = FrameOrigin::Tuple("https://a.example".into());
        prov.taint_flags |= TaintFlags::CROSS_ORIGIN_SUBRESOURCE;
        assert_eq!(prov.validate(), Err(ProvenanceError::OriginSetNotCanonical));

        for forged in [
            "https://bank.example/path",
            "https://user@bank.example",
            "javascript://bank.example",
            "https://bank example",
            "null",
            "https://",
            "https://bank.example:99999",
            "https://[abcd]",
            "https://[0:0:0:0:0:0:0:1]",
            "https://[::FFFF]",
            "https://BANK.example",
            "https://bank.example:0443",
        ] {
            let mut prov = provenance();
            prov.primary_origin = FrameOrigin::Tuple(forged.to_string());
            prov.origin_set = OriginSet::canonical(vec![prov.primary_origin.clone()]);
            assert_eq!(
                prov.validate(),
                Err(ProvenanceError::MalformedOrigin),
                "{forged}"
            );
        }

        let mut prov = provenance();
        prov.primary_origin = FrameOrigin::Tuple("https://other.example".into());
        assert_eq!(prov.validate(), Err(ProvenanceError::PrimaryOriginNotInSet));

        let mut prov = provenance();
        prov.redacted_regions[0].x = 750.0;
        assert_eq!(prov.validate(), Err(ProvenanceError::RegionOutOfBounds));
        let mut prov = provenance();
        prov.redacted_regions[0].width = 10.5;
        assert_eq!(prov.validate(), Err(ProvenanceError::RegionOutOfBounds));

        let mut prov = provenance();
        // Coarse but overlapping the fixture region
        // (64,64,256,64): canonical-order failure, not
        // the coarse-policy failure.
        prov.redacted_regions.push(Rect {
            x: 128.0,
            y: 64.0,
            width: 256.0,
            height: 64.0,
        });
        assert_eq!(
            prov.validate(),
            Err(ProvenanceError::RegionsNotCanonical),
            "overlapping regions were not merged"
        );

        let mut prov = provenance();
        prov.taint_flags = TaintFlags::HIDDEN_TEXT_SUPPRESSED;
        assert_eq!(prov.validate(), Err(ProvenanceError::RedactionFlagMismatch));
        let mut prov = provenance();
        prov.taint_flags |= TaintFlags::CROSS_ORIGIN_SUBRESOURCE;
        assert_eq!(
            prov.validate(),
            Err(ProvenanceError::CrossOriginFlagMismatch)
        );
        let mut prov = provenance();
        prov.taint_flags |= TaintFlags(1 << 20);
        assert_eq!(prov.validate(), Err(ProvenanceError::UnknownTaintFlags));

        let mut prov = provenance();
        prov.origin_set = OriginSet::canonical(
            (0..=MAX_FRAME_ORIGINS)
                .map(|i| FrameOrigin::Tuple(format!("https://o{i}.example")))
                .collect(),
        );
        assert_eq!(prov.validate(), Err(ProvenanceError::TooManyOrigins));

        let mut prov = provenance();
        prov.redacted_regions = (0..=MAX_REDACTED_REGIONS)
            .map(|i| Rect {
                x: (i % 20) as f32 * 40.0,
                y: (i / 20) as f32 * 40.0,
                width: 10.0,
                height: 10.0,
            })
            .collect();
        assert_eq!(prov.validate(), Err(ProvenanceError::TooManyRegions));
    }

    #[test]
    fn provenance_oversized_viewport_and_area_overflow_refused() {
        let mut prov = provenance();
        prov.viewport_width = MAX_CAPTURE_VIEWPORT_DIM + 1;
        assert_eq!(prov.validate(), Err(ProvenanceError::ViewportTooLarge));
        let mut prov = provenance();
        prov.viewport_height = u32::MAX;
        assert_eq!(prov.validate(), Err(ProvenanceError::ViewportTooLarge));
        // Canonical IPv6 origin validates.
        let mut prov = provenance();
        prov.primary_origin = FrameOrigin::Tuple("https://[::1]:8443".into());
        prov.origin_set = OriginSet::canonical(vec![prov.primary_origin.clone()]);
        assert_eq!(prov.validate(), Ok(()));
        // Area arithmetic saturates instead of wrapping
        // under the policy 50% gate.
        let mut prov = provenance();
        prov.redacted_regions = vec![Rect {
            x: 0.0,
            y: 0.0,
            width: f32::MAX,
            height: f32::MAX,
        }];
        assert_eq!(prov.redacted_area_px(), u64::MAX);
    }

    #[test]
    fn origin_explicit_default_port_rejected() {
        // Dot #88 loop 2 P3-01: canonical serialization
        // omits the default port, so the explicit
        // spelling is refused; non-default ports and the
        // other scheme's port stay valid.
        for bad in [
            "https://bank.example:443",
            "http://bank.example:80",
            "https://[::1]:443",
            "http://[::1]:80",
        ] {
            let mut prov = provenance();
            prov.primary_origin = FrameOrigin::Tuple(bad.into());
            prov.origin_set = OriginSet::canonical(vec![prov.primary_origin.clone()]);
            assert_eq!(
                prov.validate(),
                Err(ProvenanceError::MalformedOrigin),
                "{bad}"
            );
        }
        for good in [
            "https://bank.example:8443",
            "https://bank.example:80",
            "http://bank.example:443",
            "https://bank.example",
        ] {
            let mut prov = provenance();
            prov.primary_origin = FrameOrigin::Tuple(good.into());
            prov.origin_set = OriginSet::canonical(vec![prov.primary_origin.clone()]);
            assert_eq!(prov.validate(), Ok(()), "{good}");
        }
    }

    #[test]
    fn origin_set_canonical_sorts_and_dedups() {
        let set = OriginSet::canonical(vec![
            FrameOrigin::Tuple("https://b.example".into()),
            FrameOrigin::Opaque,
            FrameOrigin::Tuple("https://a.example".into()),
            FrameOrigin::Tuple("https://b.example".into()),
        ]);
        assert_eq!(
            set.origins,
            vec![
                FrameOrigin::Tuple("https://a.example".into()),
                FrameOrigin::Tuple("https://b.example".into()),
                FrameOrigin::Opaque,
            ]
        );
    }
    #[test]
    fn frame_origin_of_url_normalizes_spellings_to_one_origin() {
        // ADR-0077: the single normalization path —
        // default port, host case, and userinfo spellings
        // of one origin must compare equal everywhere
        // (renderer, policy, headless allow-list).
        let canonical = FrameOrigin::of_url("https://bank.example/login");
        assert_eq!(canonical, FrameOrigin::Tuple("https://bank.example".into()));
        assert_eq!(
            FrameOrigin::of_url("https://BANK.example:443/login?next=/home"),
            canonical
        );
        assert_eq!(
            FrameOrigin::of_url("https://user:pass@bank.example/login"),
            canonical
        );
        assert_eq!(
            FrameOrigin::of_url("http://bank.example:80/"),
            FrameOrigin::Tuple("http://bank.example".into())
        );
        assert_eq!(
            FrameOrigin::of_url("https://bank.example:8443/"),
            FrameOrigin::Tuple("https://bank.example:8443".into())
        );
        for opaque in ["about:blank", "file:///etc/passwd", "not a url", ""] {
            assert_eq!(FrameOrigin::of_url(opaque), FrameOrigin::Opaque, "{opaque}");
        }
    }

    #[test]
    fn deserialized_inbound_origin_must_be_canonical_round_trip() {
        // ADR-0079: origins arriving over IPC are
        // deserialized strings, not renderer-computed
        // values. Every non-canonical spelling of an
        // origin must refuse validation, so it cannot
        // compare unequal to the snapshot/allow-list
        // spelling at the policy gate.
        for forged in [
            "https://127.000.0.1",
            "https://0x7f.1",
            "https://2130706433",
            "https://bank.example:443",
            "https://BANK.example",
            "https://user@bank.example",
            "https://bank.example/path",
            "https://b\u{00e4}nk.example",
        ] {
            let mut prov = provenance();
            prov.primary_origin = FrameOrigin::Tuple(forged.to_string());
            prov.origin_set = OriginSet::canonical(vec![prov.primary_origin.clone()]);
            // Round-trip through the wire format first:
            // this is the deserialized inbound value.
            let bytes = postcard::to_allocvec(&prov).expect("serialize forged");
            let back: FrameProvenance = postcard::from_bytes(&bytes).expect("deserialize");
            assert_eq!(
                back.validate(),
                Err(ProvenanceError::MalformedOrigin),
                "{forged}"
            );
        }
        for good in [
            "https://bank.example",
            "https://bank.example:8443",
            "https://127.0.0.1",
            "https://[::1]:8443",
            "https://xn--bcher-kva.example",
        ] {
            let mut prov = provenance();
            prov.primary_origin = FrameOrigin::Tuple(good.to_string());
            prov.origin_set = OriginSet::canonical(vec![prov.primary_origin.clone()]);
            assert_eq!(prov.validate(), Ok(()), "{good}");
        }
    }

    #[test]
    fn provenance_fine_grained_region_refused_coarse_edge_clip_allowed() {
        // ADR-0077: exact hidden-element geometry in a
        // forged provenance is refused on receipt, in
        // each dimension independently.
        for region in [
            Rect {
                x: 10.0,
                y: 64.0,
                width: 256.0,
                height: 64.0,
            },
            Rect {
                x: 64.0,
                y: 20.0,
                width: 256.0,
                height: 64.0,
            },
            Rect {
                x: 64.0,
                y: 64.0,
                width: 100.0,
                height: 64.0,
            },
            Rect {
                x: 64.0,
                y: 64.0,
                width: 256.0,
                height: 40.0,
            },
        ] {
            let mut prov = provenance();
            prov.redacted_regions = vec![region];
            assert_eq!(
                prov.validate(),
                Err(ProvenanceError::RegionNotCoarse),
                "{region:?}"
            );
        }
        // Viewport-edge clips reveal the viewport, not
        // the secret: allowed on either axis.
        let mut prov = provenance();
        prov.redacted_regions = vec![Rect {
            x: 512.0,
            y: 512.0,
            width: 288.0,
            height: 88.0,
        }];
        assert_eq!(prov.validate(), Ok(()));
        // Whole-viewport fail-closed mask validates
        // (policy area gate denies it separately).
        prov.redacted_regions = vec![Rect {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        }];
        assert_eq!(prov.validate(), Ok(()));
    }
}
