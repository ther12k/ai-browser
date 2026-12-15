//! Agent identity primitives (#144, ADR-0102).
//!
//! Typed IDs are issued only by the shell-side
//! [`IdentityRegistry`]: the ID types have private fields
//! and no `Deserialize`, so a page or an agent cannot
//! construct or choose another principal's ID — it can
//! only present an ID the shell issued to it, and the
//! registry decides whether that ID is still live.
//!
//! Lifecycles are explicit and distinct:
//! - [`AgentId`] + [`PartitionId`] are persistent: a
//!   partition is the agent's durable storage boundary
//!   (#146) and survives reconnects.
//! - [`SessionId`] is ephemeral: one connection. A
//!   reconnect mints a *new* session; the old session
//!   carries no authority once disconnected, and a new
//!   session grants no authority by itself — authority
//!   is checked against the live registry every time.
//! - [`TabId`] (ipc_proto) is bound to exactly one
//!   agent/partition at issue and unbound on close;
//!   tab ownership groups are #145.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use ipc_proto::types::TabId;

macro_rules! opaque_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name {
            issuer: u64,
            value: u64,
        }

        impl $name {
            /// Numeric value for diagnostics only.
            /// Presenting a number is never
            /// authentication; the issuing registry's
            /// lookup is the boundary.
            pub fn get(self) -> u64 {
                self.value
            }

            /// Issuing registry instance. IDs from
            /// different registries never compare equal,
            /// even with the same numeric value.
            pub fn issuer(self) -> u64 {
                self.issuer
            }
        }
    };
}

opaque_id!(
    /// Persistent agent principal, shell-issued.
    AgentId
);
opaque_id!(
    /// Ephemeral connection session, shell-issued.
    SessionId
);
opaque_id!(
    /// Persistent storage partition, shell-issued.
    PartitionId
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AgentRecord {
    partition: PartitionId,
    live: bool,
}

/// Shell-side issuer + lifecycle registry. IDs are
/// monotonic and never reused within a registry, so a
/// stale ID can never alias a later principal.
#[derive(Debug)]
pub struct IdentityRegistry {
    issuer: u64,
    next_agent: u64,
    next_session: u64,
    next_partition: u64,
    next_tab: u64,
    agents: HashMap<AgentId, AgentRecord>,
    sessions: HashMap<SessionId, AgentId>,
    tabs: HashMap<TabId, AgentId>,
}

impl IdentityRegistry {
    /// Checked construction: issuer exhaustion is an
    /// explicit `None`, never a wrapped/reused issuer.
    pub fn new() -> Option<Self> {
        static NEXT_ISSUER: AtomicU64 = AtomicU64::new(0);
        Self::with_issuer_counter(&NEXT_ISSUER)
    }

    fn with_issuer_counter(counter: &AtomicU64) -> Option<Self> {
        let issuer = counter
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |prev| {
                prev.checked_add(1)
            })
            .ok()?
            + 1;
        Some(Self {
            issuer,
            next_agent: 0,
            next_session: 0,
            next_partition: 0,
            next_tab: 0,
            agents: HashMap::new(),
            sessions: HashMap::new(),
            tabs: HashMap::new(),
        })
    }

    /// Checked mint: counter exhaustion fails closed
    /// (`None`) in release too — never wraps into reuse.
    fn mint(next: &mut u64) -> Option<u64> {
        *next = next.checked_add(1)?;
        Some(*next)
    }

    /// Register a new agent principal with its own
    /// persistent partition.
    pub fn register_agent(&mut self) -> Option<(AgentId, PartitionId)> {
        let agent = AgentId {
            issuer: self.issuer,
            value: Self::mint(&mut self.next_agent)?,
        };
        let partition = PartitionId {
            issuer: self.issuer,
            value: Self::mint(&mut self.next_partition)?,
        };
        self.agents.insert(
            agent,
            AgentRecord {
                partition,
                live: true,
            },
        );
        Some((agent, partition))
    }

    /// The agent's partition, if the agent exists
    /// (live or retired — partition identity is
    /// persistent; authority is separate).
    pub fn partition_of(&self, agent: AgentId) -> Option<PartitionId> {
        self.agents.get(&agent).map(|r| r.partition)
    }

    pub fn is_live_agent(&self, agent: AgentId) -> bool {
        self.agents.get(&agent).is_some_and(|r| r.live)
    }

    /// Open a new ephemeral session for a live agent.
    /// Every (re)connect mints a fresh `SessionId`.
    pub fn connect(&mut self, agent: AgentId) -> Option<SessionId> {
        if !self.is_live_agent(agent) {
            return None;
        }
        let session = SessionId {
            issuer: self.issuer,
            value: Self::mint(&mut self.next_session)?,
        };
        self.sessions.insert(session, agent);
        Some(session)
    }

    /// Close a session. Returns the agent it belonged
    /// to; a disconnected session has no authority.
    pub fn disconnect(&mut self, session: SessionId) -> Option<AgentId> {
        self.sessions.remove(&session)
    }

    /// Identity binding only: the session is live
    /// *and* belongs to `agent` *and* the agent is
    /// live. This is not permission for an action —
    /// callers must separately enforce capabilities
    /// (#148). A reconnected session is a different
    /// ID, so an old session never regains binding.
    pub fn session_belongs_to(&self, session: SessionId, agent: AgentId) -> bool {
        self.sessions.get(&session) == Some(&agent) && self.is_live_agent(agent)
    }

    /// Issue a tab bound to a live agent. The tab's
    /// partition is the agent's partition.
    pub fn issue_tab(&mut self, agent: AgentId) -> Option<TabId> {
        if !self.is_live_agent(agent) {
            return None;
        }
        let tab = TabId(Self::mint(&mut self.next_tab)?);
        self.tabs.insert(tab, agent);
        Some(tab)
    }

    pub fn tab_owner(&self, tab: TabId) -> Option<AgentId> {
        self.tabs.get(&tab).copied()
    }

    pub fn close_tab(&mut self, tab: TabId) -> Option<AgentId> {
        self.tabs.remove(&tab)
    }

    /// Retire an agent: all its sessions lose authority
    /// and its tabs are unbound. The partition record
    /// remains addressable for storage cleanup (#146),
    /// but nothing can act as the agent again.
    pub fn retire_agent(&mut self, agent: AgentId) -> bool {
        let Some(record) = self.agents.get_mut(&agent) else {
            return false;
        };
        if !record.live {
            return false;
        }
        record.live = false;
        self.sessions.retain(|_, owner| *owner != agent);
        self.tabs.retain(|_, owner| *owner != agent);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_ids_are_distinct_and_never_reused() {
        let mut reg = IdentityRegistry::new().expect("registry");
        let (a1, p1) = reg.register_agent().expect("register");
        let (a2, p2) = reg.register_agent().expect("register");
        assert_ne!(a1, a2);
        assert_ne!(p1, p2);
        assert_eq!(reg.partition_of(a1), Some(p1));
        assert_eq!(reg.partition_of(a2), Some(p2));
        // Retire + register again: fresh IDs, no aliasing.
        assert!(reg.retire_agent(a1));
        let (a3, p3) = reg.register_agent().expect("register");
        assert_ne!(a3, a1);
        assert_ne!(p3, p1);
    }

    #[test]
    fn identity_reconnect_mints_new_session_old_has_no_authority() {
        let mut reg = IdentityRegistry::new().expect("registry");
        let (agent, partition) = reg.register_agent().expect("register");
        let s1 = reg.connect(agent).expect("connect");
        assert!(reg.session_belongs_to(s1, agent));
        assert_eq!(reg.disconnect(s1), Some(agent));
        assert!(!reg.session_belongs_to(s1, agent));
        // Reconnect: new session, same persistent
        // partition, old session stays dead.
        let s2 = reg.connect(agent).expect("reconnect");
        assert_ne!(s1, s2);
        assert!(reg.session_belongs_to(s2, agent));
        assert!(!reg.session_belongs_to(s1, agent));
        assert_eq!(reg.partition_of(agent), Some(partition));
    }

    #[test]
    fn identity_session_cannot_authorize_another_agent() {
        let mut reg = IdentityRegistry::new().expect("registry");
        let (a1, _) = reg.register_agent().expect("register");
        let (a2, _) = reg.register_agent().expect("register");
        let s1 = reg.connect(a1).expect("connect");
        assert!(reg.session_belongs_to(s1, a1));
        assert!(!reg.session_belongs_to(s1, a2));
    }

    #[test]
    fn identity_tab_bound_to_owner_until_close() {
        let mut reg = IdentityRegistry::new().expect("registry");
        let (a1, _) = reg.register_agent().expect("register");
        let (a2, _) = reg.register_agent().expect("register");
        let tab = reg.issue_tab(a1).expect("tab");
        assert_eq!(reg.tab_owner(tab), Some(a1));
        assert_ne!(reg.tab_owner(tab), Some(a2));
        assert_eq!(reg.close_tab(tab), Some(a1));
        assert_eq!(reg.tab_owner(tab), None);
        // A later tab never reuses the closed ID.
        let tab2 = reg.issue_tab(a2).expect("tab2");
        assert_ne!(tab, tab2);
    }

    #[test]
    fn identity_retire_revokes_sessions_and_tabs_partition_remains() {
        let mut reg = IdentityRegistry::new().expect("registry");
        let (agent, partition) = reg.register_agent().expect("register");
        let session = reg.connect(agent).expect("connect");
        let tab = reg.issue_tab(agent).expect("tab");
        assert!(reg.retire_agent(agent));
        assert!(!reg.is_live_agent(agent));
        assert!(!reg.session_belongs_to(session, agent));
        assert_eq!(reg.tab_owner(tab), None);
        assert_eq!(reg.connect(agent), None);
        assert_eq!(reg.issue_tab(agent), None);
        // Partition identity persists for cleanup, and
        // retiring twice is a no-op.
        assert_eq!(reg.partition_of(agent), Some(partition));
        assert!(!reg.retire_agent(agent));
    }
    #[test]
    fn identity_ids_from_other_registry_never_authorize() {
        let mut reg_a = IdentityRegistry::new().expect("registry");
        let mut reg_b = IdentityRegistry::new().expect("registry");
        let (agent_a, _) = reg_a.register_agent().expect("register a");
        let (agent_b, _) = reg_b.register_agent().expect("register b");
        // Same numeric value, different issuer.
        assert_eq!(agent_a.get(), agent_b.get());
        assert_ne!(agent_a, agent_b);
        let session_a = reg_a.connect(agent_a).expect("connect a");
        assert!(!reg_b.session_belongs_to(session_a, agent_b));
        assert_eq!(reg_b.connect(agent_a), None);
        assert_eq!(reg_b.issue_tab(agent_a), None);
        assert_eq!(reg_b.partition_of(agent_a), None);
    }

    #[test]
    fn identity_counter_exhaustion_fails_closed() {
        let mut reg = IdentityRegistry::new().expect("registry");
        reg.next_agent = u64::MAX;
        assert_eq!(reg.register_agent(), None);
        let (agent, _) = {
            reg.next_agent = 0;
            reg.register_agent().expect("register")
        };
        reg.next_session = u64::MAX;
        assert_eq!(reg.connect(agent), None);
        reg.next_tab = u64::MAX;
        assert_eq!(reg.issue_tab(agent), None);
    }
    #[test]
    fn identity_issuer_exhaustion_fails_closed_without_mutation() {
        let counter = AtomicU64::new(u64::MAX - 1);
        let reg = IdentityRegistry::with_issuer_counter(&counter).expect("last issuer");
        assert_eq!(reg.issuer, u64::MAX);
        assert!(IdentityRegistry::with_issuer_counter(&counter).is_none());
        assert_eq!(counter.load(Ordering::Relaxed), u64::MAX);
    }
}
