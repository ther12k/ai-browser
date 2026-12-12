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

/// Incremented on every layout commit or DOM mutation affecting interactive nodes.
/// Used for optimistic concurrency checks when executing AI actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct DomEpoch(pub u64);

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

/// Reference to a shared-memory RGBA buffer so pixel frames never block the IPC pipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShmFrameDescriptor {
    pub shm_key: String,
    pub width: u32,
    pub height: u32,
    pub byte_len: usize,
    pub stride: u32,
}
