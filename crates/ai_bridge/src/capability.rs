//! Capability engine (#148, ADR-0106).
//!
//! A capability is a shell-issued, scoped, expiring,
//! revocable grant: {agent, session, tab scope, origins,
//! actions, expiry, approval mode, revocation
//! generation}. The shell validates every agent action
//! against a presented [`CapabilityId`] before dispatch
//! (#149/#150 wiring); this module is the decision
//! engine only and performs no action itself.
//!
//! Default-deny: an unknown, expired, revoked, stale, or
//! out-of-scope capability denies. Grants are immutable
//! once issued — there is no API to widen scope, extend
//! expiry, or change approval — so page content (or the
//! agent) cannot expand a grant; only the shell can
//! issue a new one or revoke. Redirects must be
//! re-authorized against the target origin
//! ([`CapabilityEngine::authorize_redirect`]); an
//! allowed initial origin never authorizes the hop.
//!
//! Audit records are redacted: sequence, action, and
//! decision/reason only — never origins, URLs, or
//! session/capability values.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};

use ipc_proto::types::TabId;

use crate::identity::{AgentId, IdentityRegistry, SessionId, TabOp};

pub const MAX_ORIGINS_PER_CAPABILITY: usize = 32;
pub const MAX_TABS_PER_CAPABILITY: usize = 64;
/// Cap on simultaneously retained usable grants.
/// Revoked, expired, and stale-generation records are
/// reclaimed at issue time, so ordinary lifecycle churn
/// never exhausts the engine; IDs are never reused and
/// reclaimed handles deny as unknown.
pub const MAX_CAPABILITIES: usize = 1024;
/// Grants are short-lived by construction: at most 24h.
pub const MAX_TTL_SECS: u64 = 24 * 60 * 60;
const AUDIT_CAPACITY: usize = 256;

/// Opaque capability handle, shell-issued. Private
/// fields and no `Deserialize`: presenting a number is
/// never authentication; the engine lookup decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CapabilityId {
    issuer: u64,
    value: u64,
}

impl CapabilityId {
    /// Numeric value for diagnostics only.
    pub fn get(self) -> u64 {
        self.value
    }
}

/// Agent action a capability may scope. Mirrors the
/// MCP surface planned in #149 (read) / #150 (actions).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CapabilityAction {
    Read,
    Navigate,
    Click,
    Type,
    Submit,
}

impl CapabilityAction {
    fn tab_op(self) -> TabOp {
        match self {
            Self::Read => TabOp::Read,
            Self::Navigate | Self::Click | Self::Type | Self::Submit => TabOp::Control,
        }
    }

    fn audit_kind(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Navigate => "navigate",
            Self::Click => "click",
            Self::Type => "type",
            Self::Submit => "submit",
        }
    }
}

/// Which of the agent's tabs a grant covers. Ownership
/// is still checked live on every authorization, so
/// `OwnedTabs` never reaches another agent's tab, and a
/// closed tab authorizes nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabScope {
    OwnedTabs,
    Tabs(Vec<TabId>),
}

/// Whether each use needs fresh human confirmation.
/// The confirmation flag is shell-supplied at
/// authorization time; page/agent data can never set it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalMode {
    AutoAllow,
    HumanConfirmationRequired,
}

/// Shell-supplied grant specification. Validated and
/// canonicalized at issue; invalid specs issue nothing.
#[derive(Debug, Clone)]
pub struct CapabilitySpec {
    pub agent: AgentId,
    pub session: SessionId,
    pub tab_scope: TabScope,
    pub origins: Vec<String>,
    pub actions: Vec<CapabilityAction>,
    pub expires_at_unix: u64,
    pub approval: ApprovalMode,
}

/// One authorization request, assembled by the shell
/// from the live dispatch context — never from page
/// content. `target` is the URL/origin being acted on
/// (for a redirect hop, the hop target).
#[derive(Debug, Clone, Copy)]
pub struct CapabilityRequest<'a> {
    pub session: SessionId,
    pub tab: TabId,
    pub action: CapabilityAction,
    pub target: &'a str,
    pub now_unix: u64,
    pub human_confirmed: bool,
}

/// Redacted denial reason: a category, never the
/// offending origin/URL/ID values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyReason {
    UnknownCapability,
    Revoked,
    StaleGeneration,
    Expired,
    SessionMismatch,
    TabOutOfScope,
    ActionNotGranted,
    OriginNotGranted,
}

/// Authorization outcome. `RequireConfirmation` is not
/// permission: the shell must obtain human confirmation
/// and re-authorize with `human_confirmed: true`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityDecision {
    Allow,
    RequireConfirmation,
    Deny(DenyReason),
}

/// Redacted audit record: no origins, URLs, or
/// capability/session values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityAuditRecord {
    pub seq: u64,
    pub action_kind: &'static str,
    pub decision: CapabilityDecision,
}

#[derive(Debug)]
struct Grant {
    agent: AgentId,
    session: SessionId,
    tab_scope: TabScope,
    origins: HashSet<String>,
    actions: HashSet<CapabilityAction>,
    expires_at_unix: u64,
    approval: ApprovalMode,
    generation: u64,
    revoked: bool,
}

/// Canonical origin identity (same rule as #146):
/// parsed http(s) origin serialization; raw strings
/// never establish authority.
fn canonical_origin(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

/// Shell-side capability issuer + validator.
#[derive(Debug)]
pub struct CapabilityEngine {
    issuer: u64,
    next_capability: u64,
    grants: HashMap<CapabilityId, Grant>,
    /// Per-agent revocation generation. Bumping it
    /// invalidates every grant issued before the bump
    /// (stale/replay denial), without touching other
    /// agents' grants.
    generations: HashMap<AgentId, u64>,
    audit: VecDeque<CapabilityAuditRecord>,
    audit_seq: u64,
}

impl CapabilityEngine {
    /// Checked construction: issuer exhaustion is an
    /// explicit `None`, never a wrapped/reused issuer.
    pub fn new() -> Option<Self> {
        static NEXT_ISSUER: AtomicU64 = AtomicU64::new(0);
        Self::with_issuer_counter(&NEXT_ISSUER)
    }

    fn with_issuer_counter(counter: &AtomicU64) -> Option<Self> {
        let issuer = counter
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |prev| {
                prev.checked_add(1)
            })
            .ok()?
            + 1;
        Some(Self {
            issuer,
            next_capability: 0,
            grants: HashMap::new(),
            generations: HashMap::new(),
            audit: VecDeque::new(),
            audit_seq: 0,
        })
    }

    fn generation_of(&self, agent: AgentId) -> u64 {
        self.generations.get(&agent).copied().unwrap_or(0)
    }

    /// Issue a grant. Shell-only. Fails closed (`None`,
    /// nothing issued) on: dead/mismatched session,
    /// empty or oversized origin/action/tab scope,
    /// non-http(s) or unparseable origin, expiry not in
    /// the future or beyond [`MAX_TTL_SECS`], engine
    /// capacity, or counter exhaustion. Origins are
    /// stored canonicalized and deduplicated.
    pub fn issue(
        &mut self,
        registry: &IdentityRegistry,
        spec: CapabilitySpec,
        now_unix: u64,
    ) -> Option<CapabilityId> {
        if !registry.session_belongs_to(spec.session, spec.agent) {
            return None;
        }
        if spec.origins.is_empty() || spec.origins.len() > MAX_ORIGINS_PER_CAPABILITY {
            return None;
        }
        let mut origins = HashSet::new();
        for raw in &spec.origins {
            origins.insert(canonical_origin(raw)?);
        }
        if spec.actions.is_empty() {
            return None;
        }
        let actions: HashSet<CapabilityAction> = spec.actions.iter().copied().collect();
        let tab_scope = match spec.tab_scope {
            TabScope::OwnedTabs => TabScope::OwnedTabs,
            TabScope::Tabs(tabs) => {
                if tabs.is_empty() || tabs.len() > MAX_TABS_PER_CAPABILITY {
                    return None;
                }
                // Every scoped tab must be owned by the
                // agent at issue; ownership is rechecked
                // live at authorization regardless.
                if tabs
                    .iter()
                    .any(|t| registry.tab_owner(*t) != Some(spec.agent))
                {
                    return None;
                }
                let mut deduped: Vec<TabId> = Vec::new();
                for tab in tabs {
                    if !deduped.contains(&tab) {
                        deduped.push(tab);
                    }
                }
                TabScope::Tabs(deduped)
            }
        };
        if spec.expires_at_unix <= now_unix || spec.expires_at_unix - now_unix > MAX_TTL_SECS {
            return None;
        }
        self.reclaim_unusable(now_unix);
        if self.grants.len() >= MAX_CAPABILITIES {
            return None;
        }
        self.next_capability = self.next_capability.checked_add(1)?;
        let id = CapabilityId {
            issuer: self.issuer,
            value: self.next_capability,
        };
        let generation = self.generation_of(spec.agent);
        self.grants.insert(
            id,
            Grant {
                agent: spec.agent,
                session: spec.session,
                tab_scope,
                origins,
                actions,
                expires_at_unix: spec.expires_at_unix,
                approval: spec.approval,
                generation,
                revoked: false,
            },
        );
        Some(id)
    }

    /// Drop records that can never authorize again
    /// (revoked, expired at `now_unix`, or stale
    /// generation). Called at issue time before the
    /// capacity check; reclaimed handles subsequently
    /// deny as `UnknownCapability`.
    fn reclaim_unusable(&mut self, now_unix: u64) {
        let generations = &self.generations;
        self.grants.retain(|_, grant| {
            !grant.revoked
                && now_unix < grant.expires_at_unix
                && grant.generation == generations.get(&grant.agent).copied().unwrap_or(0)
        });
    }

    /// Revoke one capability. Idempotent; unknown IDs
    /// revoke nothing. A revoked grant can never be
    /// un-revoked — issue a new one instead.
    pub fn revoke(&mut self, capability: CapabilityId) -> bool {
        match self.grants.get_mut(&capability) {
            Some(grant) if !grant.revoked => {
                grant.revoked = true;
                true
            }
            _ => false,
        }
    }

    /// Revoke every grant bound to a session (e.g. on
    /// disconnect). Returns how many were revoked.
    pub fn revoke_session(&mut self, session: SessionId) -> usize {
        let mut count = 0;
        for grant in self.grants.values_mut() {
            if grant.session == session && !grant.revoked {
                grant.revoked = true;
                count += 1;
            }
        }
        count
    }

    /// Bump the agent's revocation generation: every
    /// grant issued so far for this agent becomes stale
    /// and denies, including copies replayed later.
    /// Grants issued after the bump carry the new
    /// generation. Other agents are untouched.
    pub fn revoke_agent_generation(&mut self, agent: AgentId) -> bool {
        let next = match self.generation_of(agent).checked_add(1) {
            Some(next) => next,
            None => return false,
        };
        self.generations.insert(agent, next);
        true
    }

    fn record_audit(&mut self, action: CapabilityAction, decision: CapabilityDecision) {
        self.audit_seq += 1;
        if self.audit.len() == AUDIT_CAPACITY {
            self.audit.pop_front();
        }
        self.audit.push_back(CapabilityAuditRecord {
            seq: self.audit_seq,
            action_kind: action.audit_kind(),
            decision,
        });
    }

    /// Redacted audit trail, chronological, bounded.
    pub fn audit_records(&self) -> Vec<CapabilityAuditRecord> {
        self.audit.iter().copied().collect()
    }

    /// Validate one action against a presented
    /// capability. Default-deny; every check must pass:
    /// grant exists, not revoked, current generation,
    /// not expired (`now < expires_at`), live session
    /// matching the grant's agent+session, tab in scope
    /// and still owned by the agent, action granted,
    /// canonical target origin granted. Approval mode
    /// may downgrade `Allow` to `RequireConfirmation`.
    pub fn authorize(
        &mut self,
        registry: &IdentityRegistry,
        capability: CapabilityId,
        request: CapabilityRequest<'_>,
    ) -> CapabilityDecision {
        let decision = self.decide(registry, capability, request);
        self.record_audit(request.action, decision);
        decision
    }

    fn decide(
        &self,
        registry: &IdentityRegistry,
        capability: CapabilityId,
        request: CapabilityRequest<'_>,
    ) -> CapabilityDecision {
        let Some(grant) = self.grants.get(&capability) else {
            return CapabilityDecision::Deny(DenyReason::UnknownCapability);
        };
        if grant.revoked {
            return CapabilityDecision::Deny(DenyReason::Revoked);
        }
        if grant.generation != self.generation_of(grant.agent) {
            return CapabilityDecision::Deny(DenyReason::StaleGeneration);
        }
        if request.now_unix >= grant.expires_at_unix {
            return CapabilityDecision::Deny(DenyReason::Expired);
        }
        if request.session != grant.session
            || !registry.session_belongs_to(request.session, grant.agent)
        {
            return CapabilityDecision::Deny(DenyReason::SessionMismatch);
        }
        let in_scope = match &grant.tab_scope {
            TabScope::OwnedTabs => true,
            TabScope::Tabs(tabs) => tabs.contains(&request.tab),
        };
        if !in_scope
            || !registry.authorize_tab_op(request.session, request.tab, request.action.tab_op())
        {
            return CapabilityDecision::Deny(DenyReason::TabOutOfScope);
        }
        if !grant.actions.contains(&request.action) {
            return CapabilityDecision::Deny(DenyReason::ActionNotGranted);
        }
        let Some(origin) = canonical_origin(request.target) else {
            return CapabilityDecision::Deny(DenyReason::OriginNotGranted);
        };
        if !grant.origins.contains(&origin) {
            return CapabilityDecision::Deny(DenyReason::OriginNotGranted);
        }
        if grant.approval == ApprovalMode::HumanConfirmationRequired && !request.human_confirmed {
            return CapabilityDecision::RequireConfirmation;
        }
        CapabilityDecision::Allow
    }

    /// Preflight shared by reads (#149) and actions
    /// (#150): grant exists, not revoked, current
    /// generation, not expired, bound to this live
    /// session, `action` granted, and — when a tab is
    /// named — tab in grant scope and still owned.
    /// Origin is deliberately not checked here: it is
    /// bound to the live snapshot / target and checked
    /// in [`Self::authorize`] before any output or
    /// dispatch, so a denied preflight never invokes
    /// a shell source at all.
    fn preflight_decision(
        &self,
        registry: &IdentityRegistry,
        capability: CapabilityId,
        session: SessionId,
        action: CapabilityAction,
        tab: Option<TabId>,
        now_unix: u64,
    ) -> CapabilityDecision {
        let Some(grant) = self.grants.get(&capability) else {
            return CapabilityDecision::Deny(DenyReason::UnknownCapability);
        };
        if grant.revoked {
            return CapabilityDecision::Deny(DenyReason::Revoked);
        }
        if grant.generation != self.generation_of(grant.agent) {
            return CapabilityDecision::Deny(DenyReason::StaleGeneration);
        }
        if now_unix >= grant.expires_at_unix {
            return CapabilityDecision::Deny(DenyReason::Expired);
        }
        if session != grant.session || !registry.session_belongs_to(session, grant.agent) {
            return CapabilityDecision::Deny(DenyReason::SessionMismatch);
        }
        if !grant.actions.contains(&action) {
            return CapabilityDecision::Deny(DenyReason::ActionNotGranted);
        }
        if let Some(tab) = tab {
            let in_scope = match &grant.tab_scope {
                TabScope::OwnedTabs => true,
                TabScope::Tabs(tabs) => tabs.contains(&tab),
            };
            if !in_scope || !registry.authorize_tab_op(session, tab, action.tab_op()) {
                return CapabilityDecision::Deny(DenyReason::TabOutOfScope);
            }
        }
        if grant.approval == ApprovalMode::HumanConfirmationRequired {
            return CapabilityDecision::RequireConfirmation;
        }
        CapabilityDecision::Allow
    }

    /// Preflight one tab read before any page data is
    /// requested (#149 `page.observe`): a denied,
    /// revoked, expired, out-of-scope, or
    /// confirmation-required grant must not even
    /// invoke the snapshot source.
    pub fn authorize_read_preflight(
        &mut self,
        registry: &IdentityRegistry,
        capability: CapabilityId,
        session: SessionId,
        tab: TabId,
        now_unix: u64,
    ) -> CapabilityDecision {
        let decision = self.preflight_decision(
            registry,
            capability,
            session,
            CapabilityAction::Read,
            Some(tab),
            now_unix,
        );
        self.record_audit(CapabilityAction::Read, decision);
        decision
    }

    /// Preflight one tab action before any page data
    /// is requested or anything is dispatched (#150):
    /// a denied, revoked, expired, stale-generation,
    /// out-of-scope, or ungranted-action grant must
    /// not invoke the shell snapshot/action source.
    /// `RequireConfirmation` is returned, not resolved:
    /// the caller must obtain operation-bound human
    /// confirmation and re-authorize with
    /// `human_confirmed: true` before dispatch.
    pub fn authorize_action_preflight(
        &mut self,
        registry: &IdentityRegistry,
        capability: CapabilityId,
        session: SessionId,
        tab: TabId,
        action: CapabilityAction,
        now_unix: u64,
    ) -> CapabilityDecision {
        let decision =
            self.preflight_decision(registry, capability, session, action, Some(tab), now_unix);
        self.record_audit(action, decision);
        decision
    }

    /// Tab enumeration under a read grant (#149
    /// `tabs.list`): `None` unless the preflight
    /// allows, else the owned tabs restricted to the
    /// grant's tab scope — an explicit tab grant
    /// enumerates only its scoped tabs, never the
    /// session's whole tab set. Owned tabs are
    /// derived from the registry here (#182 P3),
    /// never caller-supplied.
    pub fn authorize_session_read_tabs(
        &mut self,
        registry: &IdentityRegistry,
        capability: CapabilityId,
        session: SessionId,
        now_unix: u64,
    ) -> Option<Vec<TabId>> {
        let decision = self.preflight_decision(
            registry,
            capability,
            session,
            CapabilityAction::Read,
            None,
            now_unix,
        );
        self.record_audit(CapabilityAction::Read, decision);
        if decision != CapabilityDecision::Allow {
            return None;
        }
        let grant = self.grants.get(&capability)?;
        let owned_tabs = registry.owned_tabs(session);
        Some(match &grant.tab_scope {
            TabScope::OwnedTabs => owned_tabs,
            TabScope::Tabs(scoped) => owned_tabs
                .into_iter()
                .filter(|tab| scoped.contains(tab))
                .collect(),
        })
    }

    /// Re-evaluate a redirect hop: the target origin
    /// must independently satisfy the grant. The
    /// initial URL's allowance carries nothing over.
    pub fn authorize_redirect<'a>(
        &mut self,
        registry: &IdentityRegistry,
        capability: CapabilityId,
        mut request: CapabilityRequest<'a>,
        redirect_target: &'a str,
    ) -> CapabilityDecision {
        request.target = redirect_target;
        self.authorize(registry, capability, request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_700_000_000;
    const ORIGIN: &str = "https://example.test";

    struct Fixture {
        reg: IdentityRegistry,
        engine: CapabilityEngine,
        agent: AgentId,
        session: SessionId,
        tab: TabId,
    }

    fn fixture() -> Fixture {
        let mut reg = IdentityRegistry::new().expect("registry");
        let (agent, _) = reg.register_agent().expect("agent");
        let session = reg.connect(agent).expect("session");
        let tab = reg.issue_tab(agent).expect("tab");
        Fixture {
            reg,
            engine: CapabilityEngine::new().expect("engine"),
            agent,
            session,
            tab,
        }
    }

    fn spec(f: &Fixture) -> CapabilitySpec {
        CapabilitySpec {
            agent: f.agent,
            session: f.session,
            tab_scope: TabScope::OwnedTabs,
            origins: vec![ORIGIN.to_string()],
            actions: vec![CapabilityAction::Read, CapabilityAction::Navigate],
            expires_at_unix: NOW + 3600,
            approval: ApprovalMode::AutoAllow,
        }
    }

    fn request(f: &Fixture) -> CapabilityRequest<'static> {
        CapabilityRequest {
            session: f.session,
            tab: f.tab,
            action: CapabilityAction::Read,
            target: "https://example.test/dashboard",
            now_unix: NOW + 60,
            human_confirmed: false,
        }
    }

    #[test]
    fn capability_allows_exactly_the_granted_scope() {
        let mut f = fixture();
        let cap = f.engine.issue(&f.reg, spec(&f), NOW).expect("issue");
        assert_eq!(
            f.engine.authorize(&f.reg, cap, request(&f)),
            CapabilityDecision::Allow
        );
        // Canonical-equivalent origin (userinfo, default
        // port, path) is the same granted origin.
        let mut req = request(&f);
        req.target = "https://user:pass@example.test:443/other";
        assert_eq!(
            f.engine.authorize(&f.reg, cap, req),
            CapabilityDecision::Allow
        );
    }

    #[test]
    fn capability_default_denies_out_of_scope_every_dimension() {
        let mut f = fixture();
        let (other_agent, _) = f.reg.register_agent().expect("other");
        let other_session = f.reg.connect(other_agent).expect("other session");
        let other_tab = f.reg.issue_tab(other_agent).expect("other tab");
        let own_second_tab = f.reg.issue_tab(f.agent).expect("second tab");
        let mut scoped = spec(&f);
        scoped.tab_scope = TabScope::Tabs(vec![f.tab]);
        let cap = f.engine.issue(&f.reg, scoped, NOW).expect("issue");

        let cases: Vec<(CapabilityRequest<'_>, DenyReason)> = vec![
            (
                CapabilityRequest {
                    target: "https://evil.test/",
                    ..request(&f)
                },
                DenyReason::OriginNotGranted,
            ),
            (
                CapabilityRequest {
                    target: "https://sub.example.test/",
                    ..request(&f)
                },
                DenyReason::OriginNotGranted,
            ),
            (
                CapabilityRequest {
                    target: "file:///etc/passwd",
                    ..request(&f)
                },
                DenyReason::OriginNotGranted,
            ),
            (
                CapabilityRequest {
                    action: CapabilityAction::Submit,
                    ..request(&f)
                },
                DenyReason::ActionNotGranted,
            ),
            (
                CapabilityRequest {
                    tab: own_second_tab,
                    ..request(&f)
                },
                DenyReason::TabOutOfScope,
            ),
            (
                CapabilityRequest {
                    tab: other_tab,
                    ..request(&f)
                },
                DenyReason::TabOutOfScope,
            ),
            (
                CapabilityRequest {
                    session: other_session,
                    ..request(&f)
                },
                DenyReason::SessionMismatch,
            ),
        ];
        for (req, reason) in cases {
            assert_eq!(
                f.engine.authorize(&f.reg, cap, req),
                CapabilityDecision::Deny(reason)
            );
        }
        // Unknown capability from a foreign engine.
        let mut foreign = CapabilityEngine::new().expect("foreign");
        let foreign_cap = foreign.issue(&f.reg, spec(&f), NOW).expect("foreign issue");
        assert_eq!(foreign_cap.get(), cap.get());
        assert_eq!(
            f.engine.authorize(&f.reg, foreign_cap, request(&f)),
            CapabilityDecision::Deny(DenyReason::UnknownCapability)
        );
    }

    #[test]
    fn capability_expiry_is_exclusive_and_ttl_bounded() {
        let mut f = fixture();
        let cap = f.engine.issue(&f.reg, spec(&f), NOW).expect("issue");
        let mut req = request(&f);
        req.now_unix = NOW + 3599;
        assert_eq!(
            f.engine.authorize(&f.reg, cap, req),
            CapabilityDecision::Allow
        );
        req.now_unix = NOW + 3600;
        assert_eq!(
            f.engine.authorize(&f.reg, cap, req),
            CapabilityDecision::Deny(DenyReason::Expired)
        );
        // Already-expired and over-TTL specs issue nothing.
        let mut dead = spec(&f);
        dead.expires_at_unix = NOW;
        assert_eq!(f.engine.issue(&f.reg, dead, NOW), None);
        let mut long = spec(&f);
        long.expires_at_unix = NOW + MAX_TTL_SECS + 1;
        assert_eq!(f.engine.issue(&f.reg, long, NOW), None);
        let mut max = spec(&f);
        max.expires_at_unix = NOW + MAX_TTL_SECS;
        assert!(f.engine.issue(&f.reg, max, NOW).is_some());
    }

    #[test]
    fn capability_revocation_and_generation_stale_replay_denied() {
        let mut f = fixture();
        let cap_a = f.engine.issue(&f.reg, spec(&f), NOW).expect("cap a");
        let cap_b = f.engine.issue(&f.reg, spec(&f), NOW).expect("cap b");
        assert!(f.engine.revoke(cap_a));
        assert!(!f.engine.revoke(cap_a));
        assert_eq!(
            f.engine.authorize(&f.reg, cap_a, request(&f)),
            CapabilityDecision::Deny(DenyReason::Revoked)
        );
        assert_eq!(
            f.engine.authorize(&f.reg, cap_b, request(&f)),
            CapabilityDecision::Allow
        );
        // Generation bump stales every prior grant;
        // a fresh grant afterwards works.
        assert!(f.engine.revoke_agent_generation(f.agent));
        assert_eq!(
            f.engine.authorize(&f.reg, cap_b, request(&f)),
            CapabilityDecision::Deny(DenyReason::StaleGeneration)
        );
        let cap_c = f.engine.issue(&f.reg, spec(&f), NOW).expect("cap c");
        assert_eq!(
            f.engine.authorize(&f.reg, cap_c, request(&f)),
            CapabilityDecision::Allow
        );
        // Session revocation kills that session's
        // remaining live grant (cap_a/cap_b were
        // reclaimed as revoked/stale when cap_c issued).
        assert_eq!(f.engine.revoke_session(f.session), 1);
        assert_eq!(
            f.engine.authorize(&f.reg, cap_c, request(&f)),
            CapabilityDecision::Deny(DenyReason::Revoked)
        );
    }

    #[test]
    fn capability_dies_with_session_disconnect_reconnect_and_retire() {
        let mut f = fixture();
        let cap = f.engine.issue(&f.reg, spec(&f), NOW).expect("issue");
        assert_eq!(f.reg.disconnect(f.session), Some(f.agent));
        assert_eq!(
            f.engine.authorize(&f.reg, cap, request(&f)),
            CapabilityDecision::Deny(DenyReason::SessionMismatch)
        );
        // Reconnect mints a new session; the old grant
        // does not transfer to it.
        let session2 = f.reg.connect(f.agent).expect("reconnect");
        let mut req = request(&f);
        req.session = session2;
        assert_eq!(
            f.engine.authorize(&f.reg, cap, req),
            CapabilityDecision::Deny(DenyReason::SessionMismatch)
        );
        // Retire kills even a correctly-bound new grant.
        let mut spec2 = spec(&f);
        spec2.session = session2;
        let cap2 = f.engine.issue(&f.reg, spec2, NOW).expect("issue 2");
        assert!(f.reg.retire_agent(f.agent));
        assert_eq!(
            f.engine.authorize(&f.reg, cap2, req),
            CapabilityDecision::Deny(DenyReason::SessionMismatch)
        );
    }

    #[test]
    fn capability_human_confirmation_required_is_not_allow() {
        let mut f = fixture();
        let mut guarded = spec(&f);
        guarded.approval = ApprovalMode::HumanConfirmationRequired;
        guarded.actions = vec![CapabilityAction::Submit];
        let cap = f.engine.issue(&f.reg, guarded, NOW).expect("issue");
        let mut req = request(&f);
        req.action = CapabilityAction::Submit;
        assert_eq!(
            f.engine.authorize(&f.reg, cap, req),
            CapabilityDecision::RequireConfirmation
        );
        req.human_confirmed = true;
        assert_eq!(
            f.engine.authorize(&f.reg, cap, req),
            CapabilityDecision::Allow
        );
        // Confirmation never widens scope.
        req.target = "https://evil.test/";
        assert_eq!(
            f.engine.authorize(&f.reg, cap, req),
            CapabilityDecision::Deny(DenyReason::OriginNotGranted)
        );
    }

    #[test]
    fn capability_redirect_re_evaluates_target_origin() {
        let mut f = fixture();
        let cap = f.engine.issue(&f.reg, spec(&f), NOW).expect("issue");
        let mut req = request(&f);
        req.action = CapabilityAction::Navigate;
        assert_eq!(
            f.engine
                .authorize_redirect(&f.reg, cap, req, "https://example.test/next"),
            CapabilityDecision::Allow
        );
        assert_eq!(
            f.engine
                .authorize_redirect(&f.reg, cap, req, "https://evil.test/phish"),
            CapabilityDecision::Deny(DenyReason::OriginNotGranted)
        );
        assert_eq!(
            f.engine
                .authorize_redirect(&f.reg, cap, req, "https://example.test@evil.test/"),
            CapabilityDecision::Deny(DenyReason::OriginNotGranted)
        );
    }

    #[test]
    fn capability_issue_rejects_invalid_specs_fail_closed() {
        let mut f = fixture();
        let (other_agent, _) = f.reg.register_agent().expect("other");
        let other_tab = f.reg.issue_tab(other_agent).expect("other tab");
        let mut bad_specs: Vec<CapabilitySpec> = Vec::new();
        let mut s = spec(&f);
        s.origins = Vec::new();
        bad_specs.push(s);
        let mut s = spec(&f);
        s.origins = vec!["file:///etc".to_string()];
        bad_specs.push(s);
        let mut s = spec(&f);
        s.origins = vec!["not a url".to_string()];
        bad_specs.push(s);
        let mut s = spec(&f);
        s.actions = Vec::new();
        bad_specs.push(s);
        let mut s = spec(&f);
        s.tab_scope = TabScope::Tabs(Vec::new());
        bad_specs.push(s);
        let mut s = spec(&f);
        s.tab_scope = TabScope::Tabs(vec![other_tab]);
        bad_specs.push(s);
        let mut s = spec(&f);
        s.agent = other_agent;
        bad_specs.push(s);
        for bad in bad_specs {
            assert_eq!(f.engine.issue(&f.reg, bad, NOW), None);
        }
        // Nothing was issued by any rejected spec: the
        // first successful issue gets value 1.
        let cap = f.engine.issue(&f.reg, spec(&f), NOW).expect("issue");
        assert_eq!(cap.get(), 1);
    }

    #[test]
    fn capability_audit_is_redacted_and_bounded() {
        let mut f = fixture();
        let cap = f.engine.issue(&f.reg, spec(&f), NOW).expect("issue");
        assert_eq!(
            f.engine.authorize(&f.reg, cap, request(&f)),
            CapabilityDecision::Allow
        );
        let mut req = request(&f);
        req.target = "https://evil.test/secret-path";
        assert_eq!(
            f.engine.authorize(&f.reg, cap, req),
            CapabilityDecision::Deny(DenyReason::OriginNotGranted)
        );
        let records = f.engine.audit_records();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].seq, 1);
        assert_eq!(records[0].action_kind, "read");
        assert_eq!(records[0].decision, CapabilityDecision::Allow);
        assert_eq!(records[1].seq, 2);
        assert_eq!(
            records[1].decision,
            CapabilityDecision::Deny(DenyReason::OriginNotGranted)
        );
        // Debug rendering carries no origin/URL text.
        let rendered = format!("{records:?}");
        assert!(!rendered.contains("evil"));
        assert!(!rendered.contains("example"));
        assert!(!rendered.contains("secret"));
    }

    #[test]
    fn capability_capacity_recovers_after_revoke_generation_and_expiry() {
        let mut f = fixture();
        // Fill the engine with live grants; the next
        // issue is refused at capacity.
        let mut first = None;
        let mut last = None;
        for _ in 0..MAX_CAPABILITIES {
            let cap = f.engine.issue(&f.reg, spec(&f), NOW).expect("fill");
            if first.is_none() {
                first = Some(cap);
            }
            last = Some(cap);
        }
        let first = first.expect("first");
        let last = last.expect("last");
        assert_eq!(f.engine.issue(&f.reg, spec(&f), NOW), None);
        // Revoking one reclaims its slot at next issue;
        // the reclaimed handle still denies, IDs are
        // never reused.
        assert!(f.engine.revoke(first));
        let after_revoke = f
            .engine
            .issue(&f.reg, spec(&f), NOW)
            .expect("reclaim revoke");
        assert!(after_revoke.get() > last.get());
        assert_eq!(
            f.engine.authorize(&f.reg, first, request(&f)),
            CapabilityDecision::Deny(DenyReason::UnknownCapability)
        );
        assert_eq!(f.engine.issue(&f.reg, spec(&f), NOW), None);
        // Generation bump stales everything retained;
        // issue reclaims them all.
        assert!(f.engine.revoke_agent_generation(f.agent));
        let after_bump = f
            .engine
            .issue(&f.reg, spec(&f), NOW)
            .expect("reclaim stale");
        assert_eq!(
            f.engine.authorize(&f.reg, after_revoke, request(&f)),
            CapabilityDecision::Deny(DenyReason::UnknownCapability)
        );
        assert_eq!(
            f.engine.authorize(&f.reg, after_bump, request(&f)),
            CapabilityDecision::Allow
        );
        // Refill, then let every grant expire: issue at
        // the expiry instant reclaims the expired set.
        for _ in 1..MAX_CAPABILITIES {
            f.engine.issue(&f.reg, spec(&f), NOW).expect("refill");
        }
        assert_eq!(f.engine.issue(&f.reg, spec(&f), NOW), None);
        let mut later = spec(&f);
        later.expires_at_unix = NOW + 7200;
        let after_expiry = f
            .engine
            .issue(&f.reg, later, NOW + 3600)
            .expect("reclaim expired");
        let mut req = request(&f);
        req.now_unix = NOW + 3600;
        assert_eq!(
            f.engine.authorize(&f.reg, after_expiry, req),
            CapabilityDecision::Allow
        );
        assert_eq!(
            f.engine.authorize(&f.reg, after_bump, req),
            CapabilityDecision::Deny(DenyReason::UnknownCapability)
        );
    }

    #[test]
    fn capability_issuer_exhaustion_fails_closed() {
        let counter = AtomicU64::new(u64::MAX - 1);
        let engine = CapabilityEngine::with_issuer_counter(&counter).expect("last issuer");
        assert_eq!(engine.issuer, u64::MAX);
        assert!(CapabilityEngine::with_issuer_counter(&counter).is_none());
        assert_eq!(counter.load(Ordering::Relaxed), u64::MAX);
    }
}
