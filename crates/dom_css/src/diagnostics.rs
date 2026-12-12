//! Bounded, non-fatal CSS diagnostics (PR #72).
//!
//! Unsupported or invalid CSS used to vanish silently, which
//! made layout deltas undebuggable; making it fatal would let
//! any hostile page kill the renderer. The middle path (the
//! VelquView profile idea, adapted for untrusted web CSS):
//! record what was skipped, strictly bounded per `DomEpoch`,
//! never fail parsing. At runtime this is local telemetry
//! only — it does not enter IPC or the semantic snapshot
//! (exposing it to the agent is a separate policy decision).
//! In CI fixtures, `assert_no_diagnostics` turns it into a
//! strict gate for our own golden pages.
//!
//! Bounds, regardless of input size: at most
//! [`MAX_DIAGNOSTIC_ENTRIES`] unique `(kind, key)` entries,
//! keys truncated to [`MAX_DIAGNOSTIC_KEY_BYTES`] bytes,
//! duplicates only bump a counter, and overflow increments
//! `dropped` and sets the truncated flag instead of growing.
//! Keys are property / at-rule / selector-head names only —
//! never raw page content beyond that capped head.

use std::collections::VecDeque;

use ipc_proto::types::DomEpoch;

/// Maximum unique diagnostic entries kept per epoch.
pub const MAX_DIAGNOSTIC_ENTRIES: usize = 256;
/// Maximum bytes kept of a diagnostic key.
pub const MAX_DIAGNOSTIC_KEY_BYTES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiagKind {
    UnsupportedProperty,
    UnsupportedAtRule,
    InvalidSelector,
    InvalidDeclaration,
    UnsupportedMediaQuery,
    Truncated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diag {
    pub kind: DiagKind,
    /// Property / at-rule / selector-head name, capped at
    /// [`MAX_DIAGNOSTIC_KEY_BYTES`] bytes.
    pub key: String,
    /// How many times this exact diagnostic occurred.
    pub count: u32,
}

/// Diagnostics accumulated for one `DomEpoch`. A new epoch
/// (navigation / major mutation) resets the buffer, so
/// diagnostics never leak across pages.
#[derive(Debug, Clone)]
pub struct CssDiagnostics {
    epoch: DomEpoch,
    entries: VecDeque<Diag>,
    dropped: u64,
    truncated: bool,
}

impl CssDiagnostics {
    pub fn new(epoch: DomEpoch) -> Self {
        Self {
            epoch,
            entries: VecDeque::new(),
            dropped: 0,
            truncated: false,
        }
    }

    pub fn epoch(&self) -> DomEpoch {
        self.epoch
    }

    /// Reset the buffer when `epoch` differs from the current
    /// one; a no-op within the same epoch so several sheets
    /// of one document accumulate together.
    pub fn reset_for_epoch(&mut self, epoch: DomEpoch) {
        if epoch != self.epoch {
            self.epoch = epoch;
            self.entries.clear();
            self.dropped = 0;
            self.truncated = false;
        }
    }

    /// Record one diagnostic. Never panics, never grows past
    /// the caps: duplicates bump `count`, new keys past the
    /// entry cap bump `dropped` and set the truncated flag.
    pub fn record(&mut self, kind: DiagKind, key: &str) {
        let key = truncate_key(key);
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.kind == kind && e.key == key)
        {
            existing.count = existing.count.saturating_add(1);
            return;
        }
        if self.entries.len() >= MAX_DIAGNOSTIC_ENTRIES {
            self.dropped = self.dropped.saturating_add(1);
            self.truncated = true;
            return;
        }
        self.entries.push_back(Diag {
            kind,
            key,
            count: 1,
        });
    }

    pub fn entries(&self) -> &VecDeque<Diag> {
        &self.entries
    }

    /// Diagnostics dropped because the entry cap was full.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// True when at least one diagnostic was dropped at the
    /// cap (or a `Truncated` diagnostic was recorded).
    pub fn is_truncated(&self) -> bool {
        self.truncated
            || self
                .entries
                .iter()
                .any(|e| e.kind == DiagKind::Truncated)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.dropped == 0
    }

    pub fn count_of(&self, kind: DiagKind, key: &str) -> u32 {
        let key = truncate_key(key);
        self.entries
            .iter()
            .find(|e| e.kind == kind && e.key == key)
            .map(|e| e.count)
            .unwrap_or(0)
    }

    pub fn has_kind(&self, kind: DiagKind) -> bool {
        self.entries.iter().any(|e| e.kind == kind)
    }

    /// Strict gate for our own CI fixtures: panics with a
    /// bounded summary if anything was recorded. Runtime code
    /// must never call this on untrusted pages.
    pub fn assert_no_diagnostics(&self) {
        assert!(
            self.is_empty(),
            "expected no CSS diagnostics, got {} entries ({} dropped): {:?}",
            self.entries.len(),
            self.dropped,
            self.entries.iter().take(16).collect::<Vec<_>>()
        );
    }
}

impl Default for CssDiagnostics {
    fn default() -> Self {
        Self::new(DomEpoch(0))
    }
}

fn truncate_key(key: &str) -> String {
    if key.len() <= MAX_DIAGNOSTIC_KEY_BYTES {
        return key.to_string();
    }
    let mut end = MAX_DIAGNOSTIC_KEY_BYTES;
    while !key.is_char_boundary(end) {
        end -= 1;
    }
    key[..end].to_string()
}
