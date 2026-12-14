//! Structural resource limits for IPC messages (ADR-0097, #137).
//!
//! `framing::MAX_FRAME_BYTES` bounds one frame's encoded size, but
//! inside that frame a compromised renderer (or a buggy shell)
//! could still name unbounded collections, strings, geometry, or
//! work requests: a snapshot with millions of nodes, a navigation
//! gate with thousands of origins, a `max_nodes` that turns one
//! request into unbounded extractor work, NaN pointer geometry, or
//! an `shm_key` that is a path traversal (`../../etc/passwd` is
//! joined onto the shm directory by the shell).
//!
//! Every message received from the wire is validated here before
//! it is published, forwarded, queued, or acted on. Validation is
//! fail-closed and whole-message: an over-cap message is refused,
//! never truncated into a plausible-looking smaller one (a
//! truncated origin set or snapshot could hide exactly what the
//! caps exist to expose). Error values carry field names and
//! counts only — never page text.
//!
//! Caps are derived from what legitimate producers emit, with
//! headroom, and each constant records its derivation. They are
//! resource bounds, not policy: `PolicyEngine`, `NonceFramer`,
//! `TaintFilterConfig`, and `DomEpoch` semantics are untouched.

use crate::framing::MAX_FRAME_BYTES;
use crate::messages::{AgentAction, IpcEnvelope, NavigationGate, RendererToShell, ShellToRenderer};
use crate::types::{
    FrameProvenance, ObservedSnapshot, ProvenanceError, Rect, SemanticDiff, SemanticNode,
    SemanticSnapshot, ShmFrameDescriptor, TabId, TaintedText, MAX_CAPTURE_VIEWPORT_DIM,
    MAX_ORIGIN_LEN,
};

/// Snapshot nodes in one `SemanticTree` reply. The shell requests
/// `max_nodes = 512` and the renderer extractor caps output at the
/// requested bound; 4096 is 8x headroom while still bounding the
/// shell's per-message allocation and policy scan.
pub const MAX_SNAPSHOT_NODES: usize = 4096;
/// Added/updated/removed entries in one `SemanticDiff`, same
/// derivation as [`MAX_SNAPSHOT_NODES`].
pub const MAX_DIFF_ENTRIES: usize = 4096;
/// Entries in each `ObservedSnapshot` sidecar list
/// (readonly/form/link). Sidecars are per-node, so they share the
/// snapshot node bound.
pub const MAX_SIDECAR_ENTRIES: usize = 4096;
/// Bytes in one node's name/value/href text. The taint filter
/// bounds node text at 512 bytes and hrefs are truncated to 512
/// chars at extraction; 8192 leaves room for input values.
pub const MAX_NODE_TEXT_BYTES: usize = 8192;
/// Bytes in a document title. Titles are display text, not data.
pub const MAX_TITLE_BYTES: usize = 4096;
/// Bytes in any URL crossing IPC. Session-history and page
/// navigation URLs are already capped at 8192
/// (`MAX_HISTORY_URL_BYTES`); 16384 covers redirect-final URLs in
/// snapshot/commit messages without opening a bulk channel.
pub const MAX_URL_BYTES: usize = 16_384;
/// Origins in each `NavigationGate` list. Session policy sets are
/// operator-sized (single digits today); 256 bounds the
/// per-hop gate scan in the renderer net client.
pub const MAX_GATE_ORIGINS: usize = 256;
/// Largest `max_unconfirmed_query_len` a gate may name; the
/// default is 256 and history URLs cap at 8192.
pub const MAX_UNCONFIRMED_QUERY_LEN: usize = 8192;
/// Bytes of agent-typed text in one action. Aligns with the
/// 64 KiB form POST body cap (`MAX_FORM_POST_BODY_BYTES`): typing
/// more than a form may submit has no legitimate use.
pub const MAX_TYPE_TEXT_BYTES: usize = 64 * 1024;
/// Bytes in a `SelectOption` value (an option value, not a page).
pub const MAX_SELECT_OPTION_BYTES: usize = 4096;
/// Bytes in a human key name (`"Enter"`, `"a"`, ...).
pub const MAX_KEY_BYTES: usize = 64;
/// Largest viewport dimension (CSS px) a resize may name.
/// Captures already cap at `MAX_CAPTURE_VIEWPORT_DIM` (4096);
/// 8192 covers large displays while bounding raster allocation.
pub const MAX_VIEWPORT_DIM: u32 = 8192;
/// Scale-factor range for resize/capture, matching the raster
/// contract the shell already enforces on capture replies.
pub const MIN_SCALE_FACTOR: f32 = 0.25;
pub const MAX_SCALE_FACTOR: f32 = 4.0;
/// Largest `max_nodes` a `GetSemanticTree` request may name. The
/// shell sends 512; the extractor's actionability work budget
/// scales with this value, so an uncapped request is a
/// work-amplification knob against the renderer.
pub const MAX_SEMANTIC_NODES_REQUEST: u32 = 2048;
/// `WaitForNetworkIdle` bounds: a quiet window or timeout beyond
/// these holds the renderer's sequential IPC loop hostage.
pub const MAX_IDLE_QUIET_MS: u32 = 10_000;
pub const MAX_IDLE_TIMEOUT_MS: u32 = 60_000;
/// Set-of-Mark boxes in one `ViewportCaptured` (per-node, shares
/// the snapshot bound).
pub const MAX_SOM_BOXES: usize = 4096;
/// PNG bytes in one capture reply: the frame cap itself. A PNG
/// that cannot fit one frame must be refused by the producer,
/// never split or truncated.
pub const MAX_PNG_BYTES: usize = MAX_FRAME_BYTES;
/// Bytes in a `StructuredApiIntercepted` body preview. The net
/// client previews 2048 chars; 16384 bytes covers multibyte text.
pub const MAX_BODY_PREVIEW_BYTES: usize = 16_384;
/// Bytes in an `shm_key`. Producer keys are short identifiers;
/// the key is joined onto a directory path by the receiver, so
/// the charset is restricted separately (see
/// [`validate_shm_descriptor`]).
pub const MAX_SHM_KEY_BYTES: usize = 128;
/// Largest shm frame dimension (px) and byte length. A viewport
/// frame at the capture cap and max scale is 16384px per axis;
/// byte length is additionally pinned to `stride * height`.
pub const MAX_SHM_DIM: u32 = 16_384;
pub const MAX_SHM_BYTES: usize = 256 * 1024 * 1024;
/// Pending RPCs one tab client may hold. Each waiter is a
/// oneshot plus bookkeeping; the shell issues requests
/// sequentially per tab in practice, so 64 is generous while
/// bounding a runaway caller.
pub const MAX_PENDING_RPCS: usize = 64;

/// Why a wire message was refused. Field names and counts only —
/// no page text, URLs, or origins ride an error value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LimitError {
    #[error("ipc envelope tab mismatch: expected {expected:?}, got {actual:?}")]
    TabMismatch { expected: TabId, actual: TabId },
    #[error("ipc field {field} has {len} entries, cap is {max}")]
    TooMany {
        field: &'static str,
        len: usize,
        max: usize,
    },
    #[error("ipc field {field} is {len} bytes, cap is {max}")]
    TooLong {
        field: &'static str,
        len: usize,
        max: usize,
    },
    #[error("ipc field {field} is not finite")]
    NonFinite { field: &'static str },
    #[error("ipc field {field} is out of range")]
    OutOfRange { field: &'static str },
    #[error("ipc shm_key is not a plain identifier")]
    InvalidShmKey,
    #[error("ipc shm descriptor size fields are inconsistent")]
    ShmSizeMismatch,
    #[error("ipc frame provenance refused: {0}")]
    Provenance(#[from] ProvenanceError),
}

fn check_count(field: &'static str, len: usize, max: usize) -> Result<(), LimitError> {
    if len > max {
        return Err(LimitError::TooMany { field, len, max });
    }
    Ok(())
}

fn check_len(field: &'static str, len: usize, max: usize) -> Result<(), LimitError> {
    if len > max {
        return Err(LimitError::TooLong { field, len, max });
    }
    Ok(())
}

fn check_finite(field: &'static str, values: &[f32]) -> Result<(), LimitError> {
    if values.iter().any(|v| !v.is_finite()) {
        return Err(LimitError::NonFinite { field });
    }
    Ok(())
}

fn check_rect(field: &'static str, rect: &Rect) -> Result<(), LimitError> {
    check_finite(field, &[rect.x, rect.y, rect.width, rect.height])?;
    if rect.width < 0.0 || rect.height < 0.0 {
        return Err(LimitError::OutOfRange { field });
    }
    Ok(())
}

fn check_tainted(field: &'static str, text: &TaintedText, max: usize) -> Result<(), LimitError> {
    // Deserialization constructs TaintedText directly, bypassing
    // from_untrusted's bidi/tag stripping. Wire text carrying
    // those controls was not produced by a legitimate renderer;
    // refuse it whole rather than re-cleaning into a different
    // string than the sender named.
    let raw = text.as_untrusted_str();
    check_len(field, raw.len(), max)?;
    if raw.chars().any(|c| {
        matches!(
            c,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{FEFF}'
                | '\u{E0000}'..='\u{E007F}'
        )
    }) {
        return Err(LimitError::OutOfRange { field });
    }
    Ok(())
}

fn check_gate(gate: &NavigationGate) -> Result<(), LimitError> {
    check_count(
        "gate.blocked_origins",
        gate.blocked_origins.len(),
        MAX_GATE_ORIGINS,
    )?;
    check_count(
        "gate.approved_origins",
        gate.approved_origins.len(),
        MAX_GATE_ORIGINS,
    )?;
    for origin in gate
        .blocked_origins
        .iter()
        .chain(gate.approved_origins.iter())
        .chain(gate.restricted_origin.iter())
        .chain(gate.from_origin.iter())
    {
        check_len("gate.origin", origin.len(), MAX_ORIGIN_LEN)?;
    }
    if gate.max_unconfirmed_query_len > MAX_UNCONFIRMED_QUERY_LEN {
        return Err(LimitError::OutOfRange {
            field: "gate.max_unconfirmed_query_len",
        });
    }
    Ok(())
}

fn check_node(node: &SemanticNode) -> Result<(), LimitError> {
    check_tainted("node.name", &node.name, MAX_NODE_TEXT_BYTES)?;
    if let Some(value) = &node.value {
        check_tainted("node.value", value, MAX_NODE_TEXT_BYTES)?;
    }
    if let Some(href) = &node.href {
        check_tainted("node.href", href, MAX_NODE_TEXT_BYTES)?;
    }
    check_rect("node.bounds", &node.bounds)
}

fn check_snapshot(snapshot: &SemanticSnapshot) -> Result<(), LimitError> {
    check_len("snapshot.url", snapshot.url.len(), MAX_URL_BYTES)?;
    check_tainted("snapshot.title", &snapshot.title, MAX_TITLE_BYTES)?;
    check_rect("snapshot.viewport", &snapshot.viewport)?;
    check_finite(
        "snapshot.scroll_offset",
        &[snapshot.scroll_offset.0, snapshot.scroll_offset.1],
    )?;
    check_count("snapshot.nodes", snapshot.nodes.len(), MAX_SNAPSHOT_NODES)?;
    for node in &snapshot.nodes {
        check_node(node)?;
    }
    Ok(())
}

fn check_observed(observed: &ObservedSnapshot) -> Result<(), LimitError> {
    check_snapshot(&observed.snapshot)?;
    check_count(
        "observed.readonly_nodes",
        observed.readonly_nodes.len(),
        MAX_SIDECAR_ENTRIES,
    )?;
    check_count(
        "observed.form_actions",
        observed.form_actions.len(),
        MAX_SIDECAR_ENTRIES,
    )?;
    check_count(
        "observed.form_post_bodies",
        observed.form_post_bodies.len(),
        MAX_SIDECAR_ENTRIES,
    )?;
    check_count(
        "observed.form_post_field_lens",
        observed.form_post_field_lens.len(),
        MAX_SIDECAR_ENTRIES,
    )?;
    check_count(
        "observed.link_destinations",
        observed.link_destinations.len(),
        MAX_SIDECAR_ENTRIES,
    )?;
    // Sidecar destinations are whole URLs the policy gate must
    // measure entire; over-cap refuses whole, never truncates.
    for (_, destination) in observed
        .form_actions
        .iter()
        .chain(observed.link_destinations.iter())
    {
        check_tainted("observed.destination", destination, MAX_URL_BYTES)?;
    }
    Ok(())
}

fn check_diff(diff: &SemanticDiff) -> Result<(), LimitError> {
    check_count("diff.added", diff.added.len(), MAX_DIFF_ENTRIES)?;
    check_count("diff.updated", diff.updated.len(), MAX_DIFF_ENTRIES)?;
    check_count("diff.removed", diff.removed.len(), MAX_DIFF_ENTRIES)?;
    for node in diff.added.iter().chain(diff.updated.iter()) {
        check_node(node)?;
    }
    Ok(())
}

/// An `shm_key` is joined onto the receiver's shm directory, so
/// it must be a plain identifier: no separators, no dots, no
/// traversal. Size fields must agree exactly
/// (`byte_len == stride * height`, `stride >= width * 4`) under
/// checked arithmetic.
pub fn validate_shm_descriptor(desc: &ShmFrameDescriptor) -> Result<(), LimitError> {
    check_len("shm_key", desc.shm_key.len(), MAX_SHM_KEY_BYTES)?;
    if desc.shm_key.is_empty()
        || !desc
            .shm_key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(LimitError::InvalidShmKey);
    }
    if desc.width == 0
        || desc.height == 0
        || desc.width > MAX_SHM_DIM
        || desc.height > MAX_SHM_DIM
        || desc.byte_len > MAX_SHM_BYTES
    {
        return Err(LimitError::OutOfRange { field: "shm_frame" });
    }
    let row_bytes = (desc.width as usize)
        .checked_mul(4)
        .ok_or(LimitError::ShmSizeMismatch)?;
    if (desc.stride as usize) < row_bytes {
        return Err(LimitError::ShmSizeMismatch);
    }
    let expected = (desc.stride as usize)
        .checked_mul(desc.height as usize)
        .ok_or(LimitError::ShmSizeMismatch)?;
    if expected != desc.byte_len {
        return Err(LimitError::ShmSizeMismatch);
    }
    Ok(())
}

fn check_provenance(provenance: &FrameProvenance) -> Result<(), LimitError> {
    provenance.validate().map_err(LimitError::from)
}

fn check_scale(field: &'static str, scale: f32) -> Result<(), LimitError> {
    check_finite(field, &[scale])?;
    if !(MIN_SCALE_FACTOR..=MAX_SCALE_FACTOR).contains(&scale) {
        return Err(LimitError::OutOfRange { field });
    }
    Ok(())
}

fn check_action(action: &AgentAction) -> Result<(), LimitError> {
    match action {
        AgentAction::TypeText { text, .. } => {
            check_len("action.type_text", text.len(), MAX_TYPE_TEXT_BYTES)
        }
        AgentAction::SelectOption { option_value, .. } => check_len(
            "action.select_option",
            option_value.len(),
            MAX_SELECT_OPTION_BYTES,
        ),
        AgentAction::ScrollBy { delta_x, delta_y }
        | AgentAction::ScrollContainer {
            delta_x, delta_y, ..
        } => check_finite("action.scroll_delta", &[*delta_x, *delta_y]),
        _ => Ok(()),
    }
}

/// Validate one shell -> renderer message. The shell is the
/// privileged side, but the renderer is a sandboxed worker whose
/// sequential loop must not be held hostage by an unbounded
/// request (work amplification, giant typed text, NaN geometry).
pub fn validate_shell_message(msg: &ShellToRenderer) -> Result<(), LimitError> {
    match msg {
        ShellToRenderer::Navigate { url, gate } => {
            check_len("navigate.url", url.len(), MAX_URL_BYTES)?;
            check_gate(gate)
        }
        ShellToRenderer::Reload {
            expected_url, gate, ..
        } => {
            check_len("reload.expected_url", expected_url.len(), MAX_URL_BYTES)?;
            check_gate(gate)
        }
        ShellToRenderer::GoBack {
            expected_target,
            gate,
            ..
        }
        | ShellToRenderer::GoForward {
            expected_target,
            gate,
            ..
        } => {
            if let Some(target) = expected_target {
                check_len("history.expected_target", target.len(), MAX_URL_BYTES)?;
            }
            check_gate(gate)
        }
        ShellToRenderer::ResizeViewport {
            width,
            height,
            scale_factor,
        } => {
            if *width == 0
                || *height == 0
                || *width > MAX_VIEWPORT_DIM
                || *height > MAX_VIEWPORT_DIM
            {
                return Err(LimitError::OutOfRange {
                    field: "resize_viewport",
                });
            }
            check_scale("resize_viewport.scale_factor", *scale_factor)
        }
        ShellToRenderer::HumanPointerMove { x, y }
        | ShellToRenderer::HumanPointerClick { x, y, .. } => {
            check_finite("human_pointer", &[*x, *y])
        }
        ShellToRenderer::HumanKeyInput { key, .. } => {
            check_len("human_key.key", key.len(), MAX_KEY_BYTES)
        }
        ShellToRenderer::HumanScroll {
            x,
            y,
            delta_x,
            delta_y,
        } => check_finite("human_scroll", &[*x, *y, *delta_x, *delta_y]),
        ShellToRenderer::GetSemanticTree { max_nodes, .. } => {
            if *max_nodes == 0 || *max_nodes > MAX_SEMANTIC_NODES_REQUEST {
                return Err(LimitError::OutOfRange {
                    field: "get_semantic_tree.max_nodes",
                });
            }
            Ok(())
        }
        ShellToRenderer::CaptureFramePng {
            viewport_width,
            viewport_height,
            scale,
            ..
        } => {
            if *viewport_width == 0
                || *viewport_height == 0
                || *viewport_width > MAX_CAPTURE_VIEWPORT_DIM
                || *viewport_height > MAX_CAPTURE_VIEWPORT_DIM
            {
                return Err(LimitError::OutOfRange {
                    field: "capture_frame_png.viewport",
                });
            }
            check_scale("capture_frame_png.scale", *scale)
        }
        ShellToRenderer::WaitForNetworkIdle {
            quiet_window_ms,
            timeout_ms,
        } => {
            if *quiet_window_ms > MAX_IDLE_QUIET_MS || *timeout_ms > MAX_IDLE_TIMEOUT_MS {
                return Err(LimitError::OutOfRange {
                    field: "wait_for_network_idle",
                });
            }
            Ok(())
        }
        ShellToRenderer::PerformAction { action, gate, .. } => {
            check_action(action)?;
            check_gate(gate)
        }
        ShellToRenderer::PageNavigate { url, gate, .. } => {
            check_len("page_navigate.url", url.len(), MAX_URL_BYTES)?;
            check_gate(gate)
        }
        ShellToRenderer::PeekHistory { .. }
        | ShellToRenderer::Shutdown
        | ShellToRenderer::DiffSemanticTree { .. }
        | ShellToRenderer::CaptureViewport { .. } => Ok(()),
    }
}

/// Validate one renderer -> shell message. The renderer is the
/// untrusted side: nothing it sends is published, forwarded, or
/// queued until this passes.
pub fn validate_renderer_message(msg: &RendererToShell) -> Result<(), LimitError> {
    match msg {
        RendererToShell::SemanticTree { observed, .. } => check_observed(observed),
        RendererToShell::SemanticDiff { diff, .. } => match diff {
            Ok(diff) => check_diff(diff),
            Err(_) => Ok(()),
        },
        RendererToShell::ViewportCaptured {
            frame, som_boxes, ..
        } => {
            validate_shm_descriptor(frame)?;
            check_count(
                "viewport_captured.som_boxes",
                som_boxes.len(),
                MAX_SOM_BOXES,
            )?;
            for (_, rect) in som_boxes {
                check_rect("viewport_captured.som_box", rect)?;
            }
            Ok(())
        }
        RendererToShell::FramePngCapture(result) => match result {
            Ok(provenanced) => {
                let capture = &provenanced.capture;
                check_len("capture.png", capture.png.len(), MAX_PNG_BYTES)?;
                if capture.width == 0
                    || capture.height == 0
                    || capture.width > MAX_SHM_DIM
                    || capture.height > MAX_SHM_DIM
                {
                    return Err(LimitError::OutOfRange {
                        field: "capture.dimensions",
                    });
                }
                // SHA-256 hex, exactly as the producer emits it.
                if capture.sha256.len() != 64
                    || !capture.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(LimitError::OutOfRange {
                        field: "capture.sha256",
                    });
                }
                check_provenance(&provenanced.provenance)
            }
            Err(crate::messages::CaptureError::RasterFailed(reason)) => {
                check_len("capture.raster_failed", reason.len(), 1024)
            }
            Err(_) => Ok(()),
        },
        RendererToShell::HistoryTarget { url, .. } => match url {
            Some(url) => check_len("history_target.url", url.len(), MAX_URL_BYTES),
            None => Ok(()),
        },
        RendererToShell::NavigationCommitted { url, title, .. } => {
            check_len("navigation_committed.url", url.len(), MAX_URL_BYTES)?;
            check_tainted("navigation_committed.title", title, MAX_TITLE_BYTES)
        }
        RendererToShell::FramePresented { frame, .. } => validate_shm_descriptor(frame),
        RendererToShell::StructuredApiIntercepted {
            url, body_preview, ..
        } => {
            check_len("structured_api.url", url.len(), MAX_URL_BYTES)?;
            check_tainted(
                "structured_api.body_preview",
                body_preview,
                MAX_BODY_PREVIEW_BYTES,
            )
        }
        RendererToShell::PageNavigationRequested { url, .. } => {
            check_len("page_navigation_requested.url", url.len(), MAX_URL_BYTES)
        }
        RendererToShell::ActionResult(_)
        | RendererToShell::NetworkIdleReached { .. }
        | RendererToShell::NavigationFailed
        | RendererToShell::DomEpochAdvanced { .. }
        | RendererToShell::LayoutPaintEpochAdvanced { .. }
        | RendererToShell::PageHistoryTraversalRequested { .. } => Ok(()),
    }
}

/// Validate a shell -> renderer envelope: tab binding first, then
/// structural limits.
pub fn validate_shell_envelope(
    env: &IpcEnvelope<ShellToRenderer>,
    expected_tab: TabId,
) -> Result<(), LimitError> {
    if env.tab_id != expected_tab {
        return Err(LimitError::TabMismatch {
            expected: expected_tab,
            actual: env.tab_id,
        });
    }
    validate_shell_message(&env.payload)
}

/// Validate a renderer -> shell envelope: tab binding first, then
/// structural limits.
pub fn validate_renderer_envelope(
    env: &IpcEnvelope<RendererToShell>,
    expected_tab: TabId,
) -> Result<(), LimitError> {
    if env.tab_id != expected_tab {
        return Err(LimitError::TabMismatch {
            expected: expected_tab,
            actual: env.tab_id,
        });
    }
    validate_renderer_message(&env.payload)
}

/// Whether a renderer -> shell variant answers an RPC (must carry
/// the pending `request_id`) or is an unsolicited push (must carry
/// `request_id = None`). The shell classifies before publishing
/// anything: a response variant without a pending waiter — a
/// duplicate, a replay, or an unsolicited forgery — is dropped
/// whole, and a push variant naming a request id is dropped too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RendererMessageClass {
    Response,
    Push,
    /// `NavigationCommitted` only: the renderer emits it as an
    /// unsolicited push (`request_id = None`) and as the RPC
    /// reply to a navigation request (`request_id = Some`).
    /// With an id it must match a pending waiter exactly like
    /// a response; without one it is a push.
    ResponseOrPush,
}

pub fn classify_renderer_message(msg: &RendererToShell) -> RendererMessageClass {
    match msg {
        RendererToShell::SemanticTree { .. }
        | RendererToShell::SemanticDiff { .. }
        | RendererToShell::ActionResult(_)
        | RendererToShell::ViewportCaptured { .. }
        | RendererToShell::FramePngCapture(_)
        | RendererToShell::NetworkIdleReached { .. }
        | RendererToShell::HistoryTarget { .. }
        | RendererToShell::NavigationFailed => RendererMessageClass::Response,
        RendererToShell::NavigationCommitted { .. } => RendererMessageClass::ResponseOrPush,
        RendererToShell::DomEpochAdvanced { .. }
        | RendererToShell::LayoutPaintEpochAdvanced { .. }
        | RendererToShell::FramePresented { .. }
        | RendererToShell::StructuredApiIntercepted { .. }
        | RendererToShell::PageHistoryTraversalRequested { .. }
        | RendererToShell::PageNavigationRequested { .. } => RendererMessageClass::Push,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::{MouseButton, NavigationGate};
    use crate::types::{AgentNodeId, DomEpoch, LayoutPaintEpoch, NavigationId};

    #[test]
    fn shm_key_traversal_refused() {
        let desc = |key: &str| ShmFrameDescriptor {
            shm_key: key.to_string(),
            width: 100,
            height: 100,
            byte_len: 40_000,
            stride: 400,
        };
        assert_eq!(validate_shm_descriptor(&desc("test-frame_1")), Ok(()));
        for bad in ["../../etc/passwd", "a/b", "a.b", "", "a b", "..", "a\\b"] {
            assert_eq!(
                validate_shm_descriptor(&desc(bad)),
                Err(LimitError::InvalidShmKey),
                "{bad}"
            );
        }
        let mut mismatched = desc("frame");
        mismatched.byte_len = 39_999;
        assert_eq!(
            validate_shm_descriptor(&mismatched),
            Err(LimitError::ShmSizeMismatch)
        );
    }

    #[test]
    fn shell_work_amplification_refused() {
        assert!(validate_shell_message(&ShellToRenderer::GetSemanticTree {
            viewport_only: false,
            max_nodes: 512,
        })
        .is_ok());
        assert!(validate_shell_message(&ShellToRenderer::GetSemanticTree {
            viewport_only: false,
            max_nodes: u32::MAX,
        })
        .is_err());
        assert!(validate_shell_message(&ShellToRenderer::HumanPointerClick {
            x: f32::NAN,
            y: 0.0,
            button: MouseButton::Left,
        })
        .is_err());
        let gate = NavigationGate {
            blocked_origins: vec!["https://a.example".to_string(); MAX_GATE_ORIGINS + 1],
            ..NavigationGate::same_origin_only()
        };
        assert!(validate_shell_message(&ShellToRenderer::Navigate {
            url: "https://a.example/".to_string(),
            gate,
        })
        .is_err());
    }

    #[test]
    fn renderer_over_cap_snapshot_refused_whole() {
        let node = SemanticNode {
            id: AgentNodeId(1),
            parent: None,
            role: crate::types::SemanticRole::Button,
            name: TaintedText::from_untrusted("Pay".to_string()),
            value: None,
            href: None,
            bounds: Rect {
                x: 0.0,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            },
            visibility: crate::types::VisibilityState::Visible,
            interactive: true,
            disabled: false,
            focused: false,
            checked: None,
            actionable: true,
            occluded_by: None,
        };
        let observed = ObservedSnapshot {
            snapshot: SemanticSnapshot {
                epoch: DomEpoch(1),
                url: "https://example.test/".to_string(),
                title: TaintedText::from_untrusted("t".to_string()),
                viewport: Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 800.0,
                    height: 600.0,
                },
                scroll_offset: (0.0, 0.0),
                nodes: vec![node; MAX_SNAPSHOT_NODES + 1],
                has_opaque_canvas_or_webgl: false,
            },
            layout_epoch: LayoutPaintEpoch(1),
            content_valid: true,
            readonly_nodes: Vec::new(),
            form_actions: Vec::new(),
            form_post_bodies: Vec::new(),
            form_post_field_lens: Vec::new(),
            link_destinations: Vec::new(),
        };
        let msg = RendererToShell::SemanticTree {
            observed,
            navigation_id: NavigationId(1),
        };
        assert!(matches!(
            validate_renderer_message(&msg),
            Err(LimitError::TooMany {
                field: "snapshot.nodes",
                ..
            })
        ));
    }

    #[test]
    fn tab_mismatch_refused_before_payload() {
        let env = IpcEnvelope {
            tab_id: TabId(9),
            request_id: None,
            payload: ShellToRenderer::Shutdown,
        };
        assert_eq!(
            validate_shell_envelope(&env, TabId(3)),
            Err(LimitError::TabMismatch {
                expected: TabId(3),
                actual: TabId(9),
            })
        );
    }
}

/// Admission decision for one renderer -> shell envelope,
/// given whether its `request_id` names a pending waiter.
/// Pure and total so the state-transition fuzz harness can
/// drive it directly; `tab_client::reader_loop` is the only
/// production caller and applies the decision before any
/// publication, forwarding, or queueing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RendererAdmission {
    /// Resolve the pending waiter (and publish if the variant
    /// carries live state).
    Response,
    /// Unsolicited push: publish/forward/queue per variant.
    Push,
    /// Duplicate, replayed, unknown-id, or misclassified
    /// envelope: drop whole, touch no state.
    Drop,
}

pub fn admit_renderer_envelope(
    env: &IpcEnvelope<RendererToShell>,
    expected_tab: TabId,
    request_is_pending: bool,
) -> Result<RendererAdmission, LimitError> {
    validate_renderer_envelope(env, expected_tab)?;
    Ok(match classify_renderer_message(&env.payload) {
        RendererMessageClass::Response => {
            if env.request_id.is_some() && request_is_pending {
                RendererAdmission::Response
            } else {
                RendererAdmission::Drop
            }
        }
        RendererMessageClass::Push => {
            if env.request_id.is_none() {
                RendererAdmission::Push
            } else {
                RendererAdmission::Drop
            }
        }
        RendererMessageClass::ResponseOrPush => match env.request_id {
            Some(_) if request_is_pending => RendererAdmission::Response,
            Some(_) => RendererAdmission::Drop,
            None => RendererAdmission::Push,
        },
    })
}
