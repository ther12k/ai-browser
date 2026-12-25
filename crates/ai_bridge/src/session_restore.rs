//! Pure session-restore snapshot/plan seam (ADR-0125).
//!
//! This module deliberately does not capture, persist, respawn,
//! or navigate anything. It validates metadata supplied by the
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
}
