//! Session-restore snapshot/plan seam plus in-memory committed
//! history capture (ADR-0125).
//!
//! This module deliberately does not persist, respawn, or
//! navigate anything. It validates metadata supplied by the
//! trusted shell and produces a plan that a later shell slice
//! may apply only after fresh tab allocation and the normal
//! navigation policy gate for every restored entry.
//!
//! Authority is never serialized here: [`AgentId`] and
//! [`PartitionId`] remain shell-issued opaque values with no
//! `Deserialize` path. A future persistence slice must store an
//! authenticated, encrypted envelope in owner custody and ask
//! the shell registry to rebind it to live identity values;
//! numeric IDs read from disk must never become authority.

use std::collections::HashSet;
use std::num::NonZeroU64;

use ipc_proto::types::TabId;
use url::Url;

use crate::identity::{AgentId, IdentityRegistry, PartitionId, SessionId};

/// Snapshot schema understood by this module.
pub const SESSION_RESTORE_SCHEMA: u16 = 1;
/// Maximum tabs in one restore snapshot.
pub const MAX_RESTORE_TABS: usize = 32;
/// Maximum history entries retained for one tab.
pub const MAX_RESTORE_HISTORY: usize = 50;
/// Maximum bytes in one normalized history URL.
pub const MAX_RESTORE_URL_BYTES: usize = 8 * 1024;
/// Maximum bytes in one optional history title.
pub const MAX_RESTORE_TITLE_BYTES: usize = 512;
/// Maximum aggregate normalized URL bytes in one snapshot.
pub const MAX_RESTORE_TOTAL_URL_BYTES: usize = 256 * 1024;

/// Shell-issued principal binding for a snapshot.
///
/// Constructing this value does not grant authority. Planning
/// rechecks the binding against the live identity registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreBinding {
    agent: AgentId,
    partition: PartitionId,
}

impl RestoreBinding {
    pub fn new(agent: AgentId, partition: PartitionId) -> Self {
        Self { agent, partition }
    }

    pub fn agent(self) -> AgentId {
        self.agent
    }

    pub fn partition(self) -> PartitionId {
        self.partition
    }
}

/// One metadata-only history entry supplied by the shell.
///
/// There is intentionally no field for a request method, POST
/// body, form value, cookie, DOM, JS heap, or scroll state:
/// restore is a fresh idempotent GET navigation, never replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreHistoryInput {
    pub url: String,
    pub title: Option<String>,
}

impl RestoreHistoryInput {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            title: None,
        }
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }
}

/// One tab's metadata as captured from authoritative shell
/// history. `source_tab` is used only for duplicate detection
/// and diagnostics; a restore plan discards it and requires a
/// fresh [`TabId`] allocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreTabInput {
    pub source_tab: TabId,
    pub history: Vec<RestoreHistoryInput>,
    pub cursor: usize,
    pub active: bool,
}

/// Validated, normalized restore snapshot.
///
/// Fields are private so every value passed the bounds and URL
/// checks in [`SessionRestoreSnapshot::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRestoreSnapshot {
    schema: u16,
    binding: RestoreBinding,
    revision: NonZeroU64,
    tabs: Vec<RestoreTab>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RestoreTab {
    source_tab: TabId,
    history: Vec<RestoreHistoryEntry>,
    cursor: usize,
    active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RestoreHistoryEntry {
    url: String,
    title: Option<String>,
}

/// Why a snapshot or restore plan was rejected. Every variant
/// is fail-closed: no partial snapshot or plan is produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreError {
    EmptySnapshot,
    TooManyTabs,
    DuplicateSourceTab,
    InvalidSourceTab,
    ActiveTabCount,
    EmptyHistory,
    TooManyHistoryEntries,
    CursorOutOfBounds,
    InvalidUrl,
    UnsupportedScheme,
    UrlUserinfo,
    UrlTooLong,
    TitleTooLong,
    TitleControlCharacter,
    TotalUrlBytesExceeded,
    StaleRevision,
    ForeignOrDisconnectedSession,
    PartitionMismatch,
    UnknownTab,
    RevisionExhausted,
}

impl SessionRestoreSnapshot {
    /// Validate and normalize shell-supplied tab metadata.
    ///
    /// Only `http`, `https`, and exact `about:blank` entries
    /// are restorable. URLs with userinfo are rejected rather
    /// than silently rewritten. Fragments are stripped because
    /// they are never sent to an origin and can carry bearer
    /// material; query strings are retained, so any future
    /// persistence must be authenticated and encrypted.
    pub fn new(
        binding: RestoreBinding,
        revision: NonZeroU64,
        tabs: Vec<RestoreTabInput>,
    ) -> Result<Self, RestoreError> {
        if tabs.is_empty() {
            return Err(RestoreError::EmptySnapshot);
        }
        if tabs.len() > MAX_RESTORE_TABS {
            return Err(RestoreError::TooManyTabs);
        }
        if tabs.iter().filter(|tab| tab.active).count() != 1 {
            return Err(RestoreError::ActiveTabCount);
        }

        let mut seen_tabs = HashSet::with_capacity(tabs.len());
        let mut total_url_bytes = 0usize;
        let mut normalized_tabs = Vec::with_capacity(tabs.len());

        for tab in tabs {
            if tab.source_tab.0 == 0 {
                return Err(RestoreError::InvalidSourceTab);
            }
            if !seen_tabs.insert(tab.source_tab) {
                return Err(RestoreError::DuplicateSourceTab);
            }
            if tab.history.is_empty() {
                return Err(RestoreError::EmptyHistory);
            }
            if tab.history.len() > MAX_RESTORE_HISTORY {
                return Err(RestoreError::TooManyHistoryEntries);
            }
            if tab.cursor >= tab.history.len() {
                return Err(RestoreError::CursorOutOfBounds);
            }

            let mut history = Vec::with_capacity(tab.history.len());
            for entry in tab.history {
                let url = normalize_restore_url(&entry.url)?;
                total_url_bytes = total_url_bytes
                    .checked_add(url.len())
                    .ok_or(RestoreError::TotalUrlBytesExceeded)?;
                if total_url_bytes > MAX_RESTORE_TOTAL_URL_BYTES {
                    return Err(RestoreError::TotalUrlBytesExceeded);
                }
                let title = validate_title(entry.title)?;
                history.push(RestoreHistoryEntry { url, title });
            }

            normalized_tabs.push(RestoreTab {
                source_tab: tab.source_tab,
                history,
                cursor: tab.cursor,
                active: tab.active,
            });
        }

        Ok(Self {
            schema: SESSION_RESTORE_SCHEMA,
            binding,
            revision,
            tabs: normalized_tabs,
        })
    }

    pub fn schema(&self) -> u16 {
        self.schema
    }

    pub fn binding(&self) -> RestoreBinding {
        self.binding
    }

    pub fn revision(&self) -> NonZeroU64 {
        self.revision
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// Authorize and build an apply plan.
    ///
    /// The caller must present the exact current revision and
    /// a live session belonging to the bound agent; the bound
    /// partition must still be that agent's partition. This
    /// check must be repeated by the applying shell slice at
    /// navigation time, together with capability and
    /// destination-policy checks. A plan is not a navigation
    /// approval and carries no epoch or nonce to reuse.
    pub fn plan_restore(
        &self,
        registry: &IdentityRegistry,
        session: SessionId,
        expected_revision: NonZeroU64,
    ) -> Result<RestorePlan, RestoreError> {
        if expected_revision != self.revision {
            return Err(RestoreError::StaleRevision);
        }
        if !registry.session_belongs_to(session, self.binding.agent) {
            return Err(RestoreError::ForeignOrDisconnectedSession);
        }
        if registry.partition_of(self.binding.agent) != Some(self.binding.partition) {
            return Err(RestoreError::PartitionMismatch);
        }

        Ok(RestorePlan {
            binding: self.binding,
            revision: self.revision,
            tabs: self
                .tabs
                .iter()
                .map(|tab| RestoreTabPlan {
                    discarded_source_tab: tab.source_tab,
                    allocation: TabAllocation::FreshTabRequired,
                    history: tab
                        .history
                        .iter()
                        .map(|entry| RestoreNavigation {
                            url: entry.url.clone(),
                            title: entry.title.clone(),
                            gate: NavigationGate::PolicyGateRequired,
                            replay: ReplayMode::IdempotentGetOnly,
                        })
                        .collect(),
                    cursor: tab.cursor,
                    active: tab.active,
                })
                .collect(),
        })
    }
}

/// Shell-owned, in-memory capture of committed navigation
/// metadata (ADR-0125 next slice 1).
///
/// The shell feeds this only `NavigationCommitted` facts it
/// observed itself; renderer-supplied history is never trusted
/// wholesale. Capture holds no binding and grants no authority:
/// [`Self::snapshot`] requires the caller to present a live
/// shell-issued [`RestoreBinding`], and planning still rechecks
/// that binding against the identity registry. Nothing here
/// persists, respawns, or navigates.
///
/// Semantics are append-only committed history: a commit whose
/// normalized URL equals the tab's current entry (reload or
/// same-document recommit) updates that entry's title instead
/// of duplicating it. Back/forward traversal is not yet
/// distinguishable in the shell event, so traversal commits
/// append like any other commit until the IPC carries a
/// traversal kind; the cursor therefore always names the
/// latest committed entry. Every successful mutation advances
/// the revision; a rejected commit mutates nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedHistoryCapture {
    revision: NonZeroU64,
    tabs: Vec<RestoreTabInput>,
}

impl Default for CommittedHistoryCapture {
    fn default() -> Self {
        Self::new()
    }
}

impl CommittedHistoryCapture {
    pub fn new() -> Self {
        Self {
            revision: NonZeroU64::MIN,
            tabs: Vec::new(),
        }
    }

    pub fn revision(&self) -> NonZeroU64 {
        self.revision
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    fn next_revision(&self) -> Result<NonZeroU64, RestoreError> {
        self.revision
            .get()
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(RestoreError::RevisionExhausted)
    }

    /// Record one shell-observed committed navigation. The
    /// recording tab becomes the active tab. Validation runs
    /// on a candidate copy first, so any rejection (unsafe
    /// URL, oversized title, tab/total bounds) leaves the
    /// capture byte-identical and the revision unchanged.
    pub fn record_committed(
        &mut self,
        source_tab: TabId,
        url: &str,
        title: Option<String>,
    ) -> Result<NonZeroU64, RestoreError> {
        if source_tab.0 == 0 {
            return Err(RestoreError::InvalidSourceTab);
        }
        let normalized = normalize_restore_url(url)?;
        let title = validate_title(title)?;
        let revision = self.next_revision()?;

        let mut candidate = self.tabs.clone();
        match candidate
            .iter_mut()
            .find(|tab| tab.source_tab == source_tab)
        {
            Some(tab) => {
                if tab.history[tab.cursor].url == normalized {
                    tab.history[tab.cursor].title = title;
                } else {
                    // Append after the cursor; entries past it
                    // are forward history a fresh commit
                    // invalidates.
                    tab.history.truncate(tab.cursor + 1);
                    tab.history.push(RestoreHistoryInput {
                        url: normalized,
                        title,
                    });
                    if tab.history.len() > MAX_RESTORE_HISTORY {
                        let excess = tab.history.len() - MAX_RESTORE_HISTORY;
                        tab.history.drain(..excess);
                    }
                    tab.cursor = tab.history.len() - 1;
                }
            }
            None => {
                if candidate.len() >= MAX_RESTORE_TABS {
                    return Err(RestoreError::TooManyTabs);
                }
                candidate.push(RestoreTabInput {
                    source_tab,
                    history: vec![RestoreHistoryInput {
                        url: normalized,
                        title,
                    }],
                    cursor: 0,
                    active: false,
                });
            }
        }
        for tab in &mut candidate {
            tab.active = tab.source_tab == source_tab;
        }
        // Aggregate bounds (total URL bytes, shape) fail closed
        // before any mutation is kept. The binding is not
        // consulted by validation; a placeholder-free check is
        // done by summing normalized lengths directly.
        let total: usize = candidate
            .iter()
            .flat_map(|tab| tab.history.iter())
            .map(|entry| entry.url.len())
            .sum();
        if total > MAX_RESTORE_TOTAL_URL_BYTES {
            return Err(RestoreError::TotalUrlBytesExceeded);
        }
        self.tabs = candidate;
        self.revision = revision;
        Ok(revision)
    }

    /// Mark an already-captured tab active without touching
    /// its history. Unknown tabs fail closed.
    pub fn set_active(&mut self, source_tab: TabId) -> Result<NonZeroU64, RestoreError> {
        if !self.tabs.iter().any(|tab| tab.source_tab == source_tab) {
            return Err(RestoreError::UnknownTab);
        }
        let revision = self.next_revision()?;
        for tab in &mut self.tabs {
            tab.active = tab.source_tab == source_tab;
        }
        self.revision = revision;
        Ok(revision)
    }

    /// Delete one tab's captured history (close/retire/revoke).
    /// Returns `false` without a revision change when the tab
    /// was never captured. Deleting the active tab promotes
    /// the most recently captured remaining tab.
    pub fn close_tab(&mut self, source_tab: TabId) -> Result<bool, RestoreError> {
        let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.source_tab == source_tab)
        else {
            return Ok(false);
        };
        let revision = self.next_revision()?;
        let was_active = self.tabs[index].active;
        self.tabs.remove(index);
        if was_active {
            if let Some(last) = self.tabs.last_mut() {
                last.active = true;
            }
        }
        self.revision = revision;
        Ok(true)
    }

    /// Delete every captured tab (logout/revoke/shutdown).
    /// Clearing an empty capture is a no-op with no revision
    /// change, so shutdown paths may call it unconditionally.
    pub fn clear(&mut self) -> Result<bool, RestoreError> {
        if self.tabs.is_empty() {
            return Ok(false);
        }
        let revision = self.next_revision()?;
        self.tabs.clear();
        self.revision = revision;
        Ok(true)
    }

    /// Freeze the current capture into a validated snapshot
    /// bound to a live shell-issued identity. An empty capture
    /// fails with [`RestoreError::EmptySnapshot`]; there is no
    /// partial or placeholder snapshot.
    pub fn snapshot(
        &self,
        binding: RestoreBinding,
    ) -> Result<SessionRestoreSnapshot, RestoreError> {
        SessionRestoreSnapshot::new(binding, self.revision, self.tabs.clone())
    }
}

fn normalize_restore_url(raw: &str) -> Result<String, RestoreError> {
    if raw.len() > MAX_RESTORE_URL_BYTES {
        return Err(RestoreError::UrlTooLong);
    }
    if raw == "about:blank" {
        return Ok(raw.to_owned());
    }
    let mut url = Url::parse(raw).map_err(|_| RestoreError::InvalidUrl)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(RestoreError::UnsupportedScheme);
    }
    if url.host_str().is_none() {
        return Err(RestoreError::InvalidUrl);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(RestoreError::UrlUserinfo);
    }
    url.set_fragment(None);
    let normalized = url.to_string();
    if normalized.len() > MAX_RESTORE_URL_BYTES {
        return Err(RestoreError::UrlTooLong);
    }
    Ok(normalized)
}

fn validate_title(title: Option<String>) -> Result<Option<String>, RestoreError> {
    let Some(title) = title else {
        return Ok(None);
    };
    if title.len() > MAX_RESTORE_TITLE_BYTES {
        return Err(RestoreError::TitleTooLong);
    }
    if title.chars().any(char::is_control) {
        return Err(RestoreError::TitleControlCharacter);
    }
    Ok(Some(title))
}

/// Authorized metadata plan for a later shell apply slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlan {
    binding: RestoreBinding,
    revision: NonZeroU64,
    tabs: Vec<RestoreTabPlan>,
}

impl RestorePlan {
    pub fn binding(&self) -> RestoreBinding {
        self.binding
    }

    pub fn revision(&self) -> NonZeroU64 {
        self.revision
    }

    pub fn tabs(&self) -> &[RestoreTabPlan] {
        &self.tabs
    }
}

/// Restore instructions for one tab. The source ID is retained
/// only so the shell can prove it was discarded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreTabPlan {
    discarded_source_tab: TabId,
    allocation: TabAllocation,
    history: Vec<RestoreNavigation>,
    cursor: usize,
    active: bool,
}

impl RestoreTabPlan {
    pub fn discarded_source_tab(&self) -> TabId {
        self.discarded_source_tab
    }

    pub fn allocation(&self) -> TabAllocation {
        self.allocation
    }

    pub fn history(&self) -> &[RestoreNavigation] {
        &self.history
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn active(&self) -> bool {
        self.active
    }

    /// Entry the shell should navigate first, after allocating
    /// a fresh tab and passing the destination policy gate.
    pub fn current(&self) -> &RestoreNavigation {
        &self.history[self.cursor]
    }
}

/// A crashed/source tab ID must never be reused for restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabAllocation {
    FreshTabRequired,
}

/// One history entry to recreate as fresh navigation state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreNavigation {
    url: String,
    title: Option<String>,
    gate: NavigationGate,
    replay: ReplayMode,
}

impl RestoreNavigation {
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub fn gate(&self) -> NavigationGate {
        self.gate
    }

    pub fn replay(&self) -> ReplayMode {
        self.replay
    }
}

/// Restore never bypasses ADR-0082 destination policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavigationGate {
    PolicyGateRequired,
}

/// Restore never replays a non-idempotent request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayMode {
    IdempotentGetOnly,
}

/// Why preparing a restore apply failed. Fail-closed: no
/// partial apply plan is produced, so the shell must not
/// navigate any tab from a failed preparation. Fresh tab IDs
/// already handed out by the allocator are simply burned;
/// reusing them for another restore is the caller's error to
/// avoid, never a correctness requirement here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreApplyError {
    /// Allocator returned no fresh tab ID.
    AllocationFailed,
    /// Allocator returned the zero tab ID.
    InvalidFreshTab,
    /// Allocator returned a discarded source tab ID; source
    /// IDs must never be resurrected by restore.
    ReusedSourceTab,
    /// Allocator returned the same fresh ID twice.
    DuplicateFreshTab,
    /// Destination policy denied an entry that would navigate
    /// now (or a lazily gated traversal entry). The denied
    /// entry is never silently substituted with another.
    PolicyDenied,
    /// Lazy traversal index outside the tab's history.
    CursorOutOfBounds,
}

/// Apply-ready restore: every tab bound to a fresh tab ID,
/// with exactly the active tab's current entry cleared to
/// navigate now. Inactive tabs and non-current history
/// entries stay lazy: each must pass the destination policy
/// gate at activation/traversal time via
/// [`RestoreApplyTab::gate_traversal`], never at prepare time
/// in bulk (policy state may change before they are shown).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreApplyPlan {
    binding: RestoreBinding,
    revision: NonZeroU64,
    tabs: Vec<RestoreApplyTab>,
}

impl RestoreApplyPlan {
    pub fn binding(&self) -> RestoreBinding {
        self.binding
    }

    pub fn revision(&self) -> NonZeroU64 {
        self.revision
    }

    pub fn tabs(&self) -> &[RestoreApplyTab] {
        &self.tabs
    }

    /// The one tab whose current entry may navigate now.
    pub fn active_tab(&self) -> &RestoreApplyTab {
        self.tabs
            .iter()
            .find(|tab| tab.active)
            .expect("snapshot validation guarantees exactly one active tab")
    }
}

/// One tab ready to respawn under a fresh ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreApplyTab {
    fresh_tab: TabId,
    discarded_source_tab: TabId,
    history: Vec<RestoreNavigation>,
    cursor: usize,
    active: bool,
}

impl RestoreApplyTab {
    pub fn fresh_tab(&self) -> TabId {
        self.fresh_tab
    }

    pub fn discarded_source_tab(&self) -> TabId {
        self.discarded_source_tab
    }

    /// Number of lazy history entries. Entries themselves are
    /// deliberately not exposed ungated: the only ways out are
    /// [`Self::navigate_now`] (active current, already policy
    /// checked) and [`Self::gate_traversal`] (policy checked
    /// at use), so a caller cannot navigate a restored entry
    /// around destination policy.
    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn active(&self) -> bool {
        self.active
    }

    fn current(&self) -> &RestoreNavigation {
        &self.history[self.cursor]
    }

    /// Entry cleared to navigate immediately after respawn:
    /// only the active tab's current entry, and only because
    /// [`RestorePlan::prepare_apply`] already ran it through
    /// the caller's destination policy check. `None` for
    /// inactive tabs — activating one later must gate its
    /// current entry then, via [`Self::gate_traversal`].
    pub fn navigate_now(&self) -> Option<&RestoreNavigation> {
        self.active.then(|| self.current())
    }

    /// Gate one lazy history entry (back/forward traversal or
    /// inactive-tab activation) through destination policy at
    /// the moment it would be shown. Denial fails closed with
    /// no substitute destination.
    pub fn gate_traversal(
        &self,
        index: usize,
        policy: &mut dyn FnMut(&RestoreNavigation) -> bool,
    ) -> Result<&RestoreNavigation, RestoreApplyError> {
        let entry = self
            .history
            .get(index)
            .ok_or(RestoreApplyError::CursorOutOfBounds)?;
        if policy(entry) {
            Ok(entry)
        } else {
            Err(RestoreApplyError::PolicyDenied)
        }
    }
}

impl RestorePlan {
    /// Prepare this plan for shell apply (ADR-0125 slice 3
    /// core; persistence/startup wiring is a later slice).
    ///
    /// `allocate` must return a fresh, nonzero tab ID per tab,
    /// never a discarded source ID and never a repeat; any
    /// violation fails the whole preparation. `policy` is the
    /// shell's live destination-policy check and is consulted
    /// exactly once, for the active tab's current entry — the
    /// only entry that navigates now. Inactive/lazy entries
    /// are deliberately not pre-approved.
    pub fn prepare_apply(
        &self,
        allocate: &mut dyn FnMut() -> Option<TabId>,
        policy: &mut dyn FnMut(&RestoreNavigation) -> bool,
    ) -> Result<RestoreApplyPlan, RestoreApplyError> {
        // Policy first: a denied navigate-now entry burns no
        // fresh tab IDs and clones no history.
        let active = self
            .tabs
            .iter()
            .find(|tab| tab.active)
            .expect("snapshot validation guarantees exactly one active tab");
        if !policy(active.current()) {
            return Err(RestoreApplyError::PolicyDenied);
        }

        let source_ids: HashSet<TabId> = self
            .tabs
            .iter()
            .map(|tab| tab.discarded_source_tab)
            .collect();
        let mut fresh_ids = Vec::with_capacity(self.tabs.len());
        let mut seen = HashSet::with_capacity(self.tabs.len());
        for _tab in &self.tabs {
            let fresh = allocate().ok_or(RestoreApplyError::AllocationFailed)?;
            if fresh.0 == 0 {
                return Err(RestoreApplyError::InvalidFreshTab);
            }
            if source_ids.contains(&fresh) {
                return Err(RestoreApplyError::ReusedSourceTab);
            }
            if !seen.insert(fresh) {
                return Err(RestoreApplyError::DuplicateFreshTab);
            }
            fresh_ids.push(fresh);
        }

        let tabs: Vec<RestoreApplyTab> = self
            .tabs
            .iter()
            .zip(fresh_ids)
            .map(|(tab, fresh_tab)| RestoreApplyTab {
                fresh_tab,
                discarded_source_tab: tab.discarded_source_tab,
                history: tab.history.clone(),
                cursor: tab.cursor,
                active: tab.active,
            })
            .collect();

        Ok(RestoreApplyPlan {
            binding: self.binding,
            revision: self.revision,
            tabs,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry_with_agent() -> (IdentityRegistry, RestoreBinding, SessionId) {
        let mut registry = IdentityRegistry::new().expect("registry");
        let (agent, partition) = registry.register_agent().expect("agent");
        let session = registry.connect(agent).expect("session");
        (registry, RestoreBinding::new(agent, partition), session)
    }

    fn tab(source_tab: u64, urls: &[&str], cursor: usize, active: bool) -> RestoreTabInput {
        RestoreTabInput {
            source_tab: TabId(source_tab),
            history: urls
                .iter()
                .map(|url| RestoreHistoryInput::new(*url))
                .collect(),
            cursor,
            active,
        }
    }

    fn revision(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).expect("nonzero revision")
    }

    #[test]
    fn plan_requires_live_owner_exact_partition_and_revision() {
        let (mut registry, binding, session) = registry_with_agent();
        let snapshot = SessionRestoreSnapshot::new(
            binding,
            revision(7),
            vec![tab(
                41,
                &["https://example.com/a#token", "https://example.com/b"],
                1,
                true,
            )],
        )
        .expect("snapshot");

        assert_eq!(
            snapshot.plan_restore(&registry, session, revision(6)),
            Err(RestoreError::StaleRevision)
        );

        let plan = snapshot
            .plan_restore(&registry, session, revision(7))
            .expect("plan");
        assert_eq!(plan.binding(), binding);
        assert_eq!(plan.tabs().len(), 1);
        let planned = &plan.tabs()[0];
        assert_eq!(planned.discarded_source_tab(), TabId(41));
        assert_eq!(planned.allocation(), TabAllocation::FreshTabRequired);
        assert_eq!(planned.current().url(), "https://example.com/b");
        assert_eq!(planned.history()[0].url(), "https://example.com/a");
        assert_eq!(planned.current().gate(), NavigationGate::PolicyGateRequired);
        assert_eq!(planned.current().replay(), ReplayMode::IdempotentGetOnly);

        let (other_agent, _) = registry.register_agent().expect("other agent");
        let other_session = registry.connect(other_agent).expect("other session");
        assert_eq!(
            snapshot.plan_restore(&registry, other_session, revision(7)),
            Err(RestoreError::ForeignOrDisconnectedSession)
        );

        registry.disconnect(session);
        assert_eq!(
            snapshot.plan_restore(&registry, session, revision(7)),
            Err(RestoreError::ForeignOrDisconnectedSession)
        );
    }

    #[test]
    fn plan_rejects_wrong_partition_for_same_agent() {
        let (mut registry, binding, session) = registry_with_agent();
        let (_, other_partition) = registry.register_agent().expect("other agent");
        let wrong = RestoreBinding::new(binding.agent(), other_partition);
        let snapshot = SessionRestoreSnapshot::new(
            wrong,
            revision(1),
            vec![tab(1, &["about:blank"], 0, true)],
        )
        .expect("snapshot");
        assert_eq!(
            snapshot.plan_restore(&registry, session, revision(1)),
            Err(RestoreError::PartitionMismatch)
        );
    }

    #[test]
    fn snapshot_bounds_and_shape_fail_closed() {
        let (_, binding, _) = registry_with_agent();
        assert_eq!(
            SessionRestoreSnapshot::new(binding, revision(1), vec![]),
            Err(RestoreError::EmptySnapshot)
        );
        assert_eq!(
            SessionRestoreSnapshot::new(
                binding,
                revision(1),
                vec![
                    tab(1, &["https://example.com/"], 0, true),
                    tab(1, &["https://example.org/"], 0, false),
                ],
            ),
            Err(RestoreError::DuplicateSourceTab)
        );
        assert_eq!(
            SessionRestoreSnapshot::new(
                binding,
                revision(1),
                vec![tab(1, &["https://example.com/"], 1, true)],
            ),
            Err(RestoreError::CursorOutOfBounds)
        );
        assert_eq!(
            SessionRestoreSnapshot::new(
                binding,
                revision(1),
                vec![tab(1, &["https://example.com/"], 0, false)],
            ),
            Err(RestoreError::ActiveTabCount)
        );
        assert_eq!(
            SessionRestoreSnapshot::new(
                binding,
                revision(1),
                vec![tab(0, &["about:blank"], 0, true)]
            ),
            Err(RestoreError::InvalidSourceTab)
        );
    }

    #[test]
    fn snapshot_rejects_unsafe_urls_and_titles() {
        let (_, binding, _) = registry_with_agent();
        for (url, error) in [
            ("file:///etc/passwd", RestoreError::UnsupportedScheme),
            ("data:text/html,hi", RestoreError::UnsupportedScheme),
            ("https://user:pass@example.com/", RestoreError::UrlUserinfo),
            ("not a url", RestoreError::InvalidUrl),
        ] {
            assert_eq!(
                SessionRestoreSnapshot::new(binding, revision(1), vec![tab(1, &[url], 0, true)]),
                Err(error),
                "{url}"
            );
        }

        let titled = RestoreTabInput {
            source_tab: TabId(1),
            history: vec![RestoreHistoryInput::new("https://example.com/").with_title("bad\ntitle")],
            cursor: 0,
            active: true,
        };
        assert_eq!(
            SessionRestoreSnapshot::new(binding, revision(1), vec![titled]),
            Err(RestoreError::TitleControlCharacter)
        );
    }

    #[test]
    fn snapshot_resource_bounds_fail_closed() {
        let (_, binding, _) = registry_with_agent();
        let many_tabs = (1..=MAX_RESTORE_TABS as u64 + 1)
            .map(|id| tab(id, &["about:blank"], 0, id == 1))
            .collect();
        assert_eq!(
            SessionRestoreSnapshot::new(binding, revision(1), many_tabs),
            Err(RestoreError::TooManyTabs)
        );

        let many_entries = vec!["about:blank"; MAX_RESTORE_HISTORY + 1];
        assert_eq!(
            SessionRestoreSnapshot::new(binding, revision(1), vec![tab(1, &many_entries, 0, true)],),
            Err(RestoreError::TooManyHistoryEntries)
        );

        let long_url = format!("https://example.com/{}", "a".repeat(MAX_RESTORE_URL_BYTES));
        assert_eq!(
            SessionRestoreSnapshot::new(binding, revision(1), vec![tab(1, &[&long_url], 0, true)],),
            Err(RestoreError::UrlTooLong)
        );
    }
    #[test]
    fn capture_records_commits_and_snapshots_bound() {
        let (registry, binding, session) = registry_with_agent();
        let mut capture = CommittedHistoryCapture::new();
        assert_eq!(capture.snapshot(binding), Err(RestoreError::EmptySnapshot));
        let r1 = capture
            .record_committed(
                TabId(1),
                "https://example.com/a#token",
                Some("A".to_string()),
            )
            .expect("first commit");
        let r2 = capture
            .record_committed(TabId(1), "https://example.com/b", None)
            .expect("second commit");
        assert!(r2 > r1);
        // Same-URL recommit updates title, never duplicates.
        capture
            .record_committed(TabId(1), "https://example.com/b", Some("B2".to_string()))
            .expect("recommit");
        let snapshot = capture.snapshot(binding).expect("snapshot");
        assert_eq!(snapshot.revision(), capture.revision());
        let plan = snapshot
            .plan_restore(&registry, session, capture.revision())
            .expect("plan");
        let planned = &plan.tabs()[0];
        assert_eq!(planned.history().len(), 2);
        assert_eq!(planned.history()[0].url(), "https://example.com/a");
        assert_eq!(planned.current().url(), "https://example.com/b");
        assert_eq!(planned.current().title(), Some("B2"));
        assert!(planned.active());
    }

    #[test]
    fn capture_rejection_mutates_nothing() {
        let (_, binding, _) = registry_with_agent();
        let mut capture = CommittedHistoryCapture::new();
        capture
            .record_committed(TabId(1), "https://example.com/", None)
            .expect("commit");
        let before = capture.clone();
        for (tab, url, title) in [
            (TabId(1), "file:///etc/passwd", None),
            (TabId(1), "https://user:pass@example.com/", None),
            (TabId(0), "https://example.com/", None),
            (
                TabId(1),
                "https://example.com/x",
                Some("bad\ntitle".to_string()),
            ),
        ] {
            assert!(capture.record_committed(tab, url, title).is_err());
            assert_eq!(capture, before, "rejected commit mutated capture");
        }
        assert_eq!(capture.snapshot(binding).expect("snapshot").tab_count(), 1);
    }

    #[test]
    fn capture_caps_history_and_tabs_and_deletes() {
        let (_, binding, _) = registry_with_agent();
        let mut capture = CommittedHistoryCapture::new();
        for i in 0..MAX_RESTORE_HISTORY + 5 {
            capture
                .record_committed(TabId(1), &format!("https://example.com/{i}"), None)
                .expect("commit");
        }
        let snapshot = capture.snapshot(binding).expect("snapshot");
        assert_eq!(snapshot.tab_count(), 1);
        // Oldest entries dropped; cursor names the latest.
        let mut capture2 = CommittedHistoryCapture::new();
        for id in 1..=MAX_RESTORE_TABS as u64 {
            capture2
                .record_committed(TabId(id), "about:blank", None)
                .expect("tab commit");
        }
        let before = capture2.clone();
        assert_eq!(
            capture2.record_committed(TabId(999), "about:blank", None),
            Err(RestoreError::TooManyTabs)
        );
        assert_eq!(capture2, before);
        // Active follows the latest recording tab; close
        // promotes the most recent remaining tab.
        assert_eq!(
            capture2.set_active(TabId(999)),
            Err(RestoreError::UnknownTab)
        );
        assert!(capture2
            .close_tab(TabId(MAX_RESTORE_TABS as u64))
            .expect("close"));
        assert!(!capture2.close_tab(TabId(999)).expect("unknown close"));
        let snapshot = capture2.snapshot(binding).expect("snapshot after close");
        assert_eq!(snapshot.tab_count(), MAX_RESTORE_TABS - 1);
        assert!(capture2.clear().expect("clear"));
        assert!(!capture2.clear().expect("clear empty"));
        assert_eq!(capture2.snapshot(binding), Err(RestoreError::EmptySnapshot));
    }

    fn two_tab_plan() -> RestorePlan {
        let (registry, binding, session) = registry_with_agent();
        let snapshot = SessionRestoreSnapshot::new(
            binding,
            revision(3),
            vec![
                tab(
                    41,
                    &["https://example.com/a", "https://example.com/b"],
                    1,
                    true,
                ),
                tab(42, &["https://example.org/x"], 0, false),
            ],
        )
        .expect("snapshot");
        snapshot
            .plan_restore(&registry, session, revision(3))
            .expect("plan")
    }

    #[test]
    fn prepare_apply_fresh_ids_active_only_navigates_now() {
        let plan = two_tab_plan();
        let mut next = 100u64;
        let mut policy_calls: Vec<String> = Vec::new();
        let apply = plan
            .prepare_apply(
                &mut || {
                    next += 1;
                    Some(TabId(next))
                },
                &mut |entry| {
                    policy_calls.push(entry.url().to_owned());
                    true
                },
            )
            .expect("apply");
        // Policy consulted exactly once: active current only.
        assert_eq!(policy_calls, vec!["https://example.com/b".to_string()]);
        assert_eq!(apply.tabs()[0].fresh_tab(), TabId(101));
        assert_eq!(apply.tabs()[1].fresh_tab(), TabId(102));
        assert_eq!(apply.active_tab().fresh_tab(), TabId(101));
        assert_eq!(
            apply.tabs()[0].navigate_now().map(|e| e.url()),
            Some("https://example.com/b")
        );
        assert_eq!(apply.tabs()[1].navigate_now(), None);
        // History/cursor preserved for lazy traversal.
        assert_eq!(apply.tabs()[0].history_len(), 2);
        assert_eq!(apply.tabs()[0].cursor(), 1);
    }

    #[test]
    fn prepare_apply_policy_deny_fails_closed_no_substitute() {
        let plan = two_tab_plan();
        let mut next = 100u64;
        assert_eq!(
            plan.prepare_apply(
                &mut || {
                    next += 1;
                    Some(TabId(next))
                },
                // Deny active current, allow everything else:
                // preparation must still fail outright.
                &mut |entry| entry.url() != "https://example.com/b",
            ),
            Err(RestoreApplyError::PolicyDenied)
        );
    }

    #[test]
    fn prepare_apply_allocator_violations_fail_closed() {
        let plan = two_tab_plan();
        let allow = &mut |_: &RestoreNavigation| true;
        assert_eq!(
            plan.prepare_apply(&mut || None, allow),
            Err(RestoreApplyError::AllocationFailed)
        );
        assert_eq!(
            plan.prepare_apply(&mut || Some(TabId(0)), allow),
            Err(RestoreApplyError::InvalidFreshTab)
        );
        // Resurrecting either discarded source ID is refused,
        // including the other tab's source ID.
        for reused in [41u64, 42] {
            assert_eq!(
                plan.prepare_apply(&mut || Some(TabId(reused)), allow),
                Err(RestoreApplyError::ReusedSourceTab)
            );
        }
        assert_eq!(
            plan.prepare_apply(&mut || Some(TabId(7)), allow),
            Err(RestoreApplyError::DuplicateFreshTab)
        );
    }

    #[test]
    fn gate_traversal_lazy_entries_policy_checked_at_use() {
        let plan = two_tab_plan();
        let mut next = 100u64;
        let apply = plan
            .prepare_apply(
                &mut || {
                    next += 1;
                    Some(TabId(next))
                },
                &mut |_| true,
            )
            .expect("apply");
        let inactive = &apply.tabs()[1];
        assert_eq!(
            inactive.gate_traversal(0, &mut |_| true).map(|e| e.url()),
            Ok("https://example.org/x")
        );
        assert_eq!(
            inactive.gate_traversal(0, &mut |_| false),
            Err(RestoreApplyError::PolicyDenied)
        );
        assert_eq!(
            inactive.gate_traversal(1, &mut |_| true),
            Err(RestoreApplyError::CursorOutOfBounds)
        );
        // Back entry of the active tab is lazy too.
        assert_eq!(
            apply.tabs()[0].gate_traversal(0, &mut |_| false),
            Err(RestoreApplyError::PolicyDenied)
        );
    }

    #[test]
    fn prepare_apply_allocator_mid_loop_failure_no_partial() {
        // First allocation succeeds, second violates: whole
        // preparation fails, policy already consulted once
        // (active current) and no plan escapes.
        for (second, error) in [
            (None, RestoreApplyError::AllocationFailed),
            (Some(TabId(0)), RestoreApplyError::InvalidFreshTab),
            (Some(TabId(42)), RestoreApplyError::ReusedSourceTab),
            (Some(TabId(101)), RestoreApplyError::DuplicateFreshTab),
        ] {
            let plan = two_tab_plan();
            let mut calls = 0usize;
            let mut policy_calls = 0usize;
            let result = plan.prepare_apply(
                &mut || {
                    calls += 1;
                    if calls == 1 {
                        Some(TabId(101))
                    } else {
                        second
                    }
                },
                &mut |_| {
                    policy_calls += 1;
                    true
                },
            );
            assert_eq!(result, Err(error));
            assert_eq!(calls, 2);
            assert_eq!(policy_calls, 1);
        }
        // Policy deny burns no allocator calls at all.
        let plan = two_tab_plan();
        let mut alloc_calls = 0usize;
        assert_eq!(
            plan.prepare_apply(
                &mut || {
                    alloc_calls += 1;
                    Some(TabId(101))
                },
                &mut |_| false,
            ),
            Err(RestoreApplyError::PolicyDenied)
        );
        assert_eq!(alloc_calls, 0);
    }

    #[test]
    fn prepare_apply_active_second_tab_policy_once() {
        let (registry, binding, session) = registry_with_agent();
        let snapshot = SessionRestoreSnapshot::new(
            binding,
            revision(3),
            vec![
                tab(41, &["https://example.com/a"], 0, false),
                tab(
                    42,
                    &["https://example.org/x", "https://example.org/y"],
                    1,
                    true,
                ),
            ],
        )
        .expect("snapshot");
        let plan = snapshot
            .plan_restore(&registry, session, revision(3))
            .expect("plan");
        let mut next = 200u64;
        let mut policy_calls: Vec<String> = Vec::new();
        let apply = plan
            .prepare_apply(
                &mut || {
                    next += 1;
                    Some(TabId(next))
                },
                &mut |entry| {
                    policy_calls.push(entry.url().to_owned());
                    true
                },
            )
            .expect("apply");
        assert_eq!(policy_calls, vec!["https://example.org/y".to_string()]);
        assert_eq!(apply.tabs()[0].navigate_now(), None);
        assert_eq!(
            apply.tabs()[1].navigate_now().map(|e| e.url()),
            Some("https://example.org/y")
        );
        assert_eq!(apply.active_tab().fresh_tab(), TabId(202));
    }
}
