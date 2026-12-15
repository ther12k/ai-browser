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

use ipc_proto::types::TabId;

macro_rules! opaque_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(u64);

        impl $name {
            /// Numeric value for logging/serialization at
            /// the shell boundary. Presenting a number is
            /// not proof of identity; the registry lookup
            /// is.
            pub fn get(self) -> u64 {
                self.0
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
#[derive(Debug, Default)]
pub struct IdentityRegistry {
    next_agent: u64,
    next_session: u64,
    next_partition: u64,
    next_tab: u64,
    agents: HashMap<AgentId, AgentRecord>,
    sessions: HashMap<SessionId, AgentId>,
    tabs: HashMap<TabId, AgentId>,
}

impl IdentityRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn mint(next: &mut u64) -> u64 {
        *next += 1;
        *next
    }

    /// Register a new agent principal with its own
    /// persistent partition.
    pub fn register_agent(&mut self) -> (AgentId, PartitionId) {
        let agent = AgentId(Self::mint(&mut self.next_agent));
        let partition = PartitionId(Self::mint(&mut self.next_partition));
        self.agents.insert(
            agent,
            AgentRecord {
                partition,
                live: true,
            },
        );
        (agent, partition)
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
        let session = SessionId(Self::mint(&mut self.next_session));
        self.sessions.insert(session, agent);
        Some(session)
    }

    /// Close a session. Returns the agent it belonged
    /// to; a disconnected session has no authority.
    pub fn disconnect(&mut self, session: SessionId) -> Option<AgentId> {
        self.sessions.remove(&session)
    }

    /// Authority check: the session is live *and*
    /// belongs to `agent` *and* the agent is live.
    /// A reconnected session is a different ID, so an
    /// old session never regains authority.
    pub fn session_authorizes(&self, session: SessionId, agent: AgentId) -> bool {
        self.sessions.get(&session) == Some(&agent) && self.is_live_agent(agent)
    }

    /// Issue a tab bound to a live agent. The tab's
    /// partition is the agent's partition.
    pub fn issue_tab(&mut self, agent: AgentId) -> Option<TabId> {
        if !self.is_live_agent(agent) {
            return None;
        }
        let tab = TabId(Self::mint(&mut self.next_tab));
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
        let mut reg = IdentityRegistry::new();
        let (a1, p1) = reg.register_agent();
        let (a2, p2) = reg.register_agent();
        assert_ne!(a1, a2);
        assert_ne!(p1, p2);
        assert_eq!(reg.partition_of(a1), Some(p1));
        assert_eq!(reg.partition_of(a2), Some(p2));
        // Retire + register again: fresh IDs, no aliasing.
        assert!(reg.retire_agent(a1));
        let (a3, p3) = reg.register_agent();
        assert_ne!(a3, a1);
        assert_ne!(p3, p1);
    }

    #[test]
    fn identity_reconnect_mints_new_session_old_has_no_authority() {
        let mut reg = IdentityRegistry::new();
        let (agent, partition) = reg.register_agent();
        let s1 = reg.connect(agent).expect("connect");
        assert!(reg.session_authorizes(s1, agent));
        assert_eq!(reg.disconnect(s1), Some(agent));
        assert!(!reg.session_authorizes(s1, agent));
        // Reconnect: new session, same persistent
        // partition, old session stays dead.
        let s2 = reg.connect(agent).expect("reconnect");
        assert_ne!(s1, s2);
        assert!(reg.session_authorizes(s2, agent));
        assert!(!reg.session_authorizes(s1, agent));
        assert_eq!(reg.partition_of(agent), Some(partition));
    }

    #[test]
    fn identity_session_cannot_authorize_another_agent() {
        let mut reg = IdentityRegistry::new();
        let (a1, _) = reg.register_agent();
        let (a2, _) = reg.register_agent();
        let s1 = reg.connect(a1).expect("connect");
        assert!(reg.session_authorizes(s1, a1));
        assert!(!reg.session_authorizes(s1, a2));
    }

    #[test]
    fn identity_tab_bound_to_owner_until_close() {
        let mut reg = IdentityRegistry::new();
        let (a1, _) = reg.register_agent();
        let (a2, _) = reg.register_agent();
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
        let mut reg = IdentityRegistry::new();
        let (agent, partition) = reg.register_agent();
        let session = reg.connect(agent).expect("connect");
        let tab = reg.issue_tab(agent).expect("tab");
        assert!(reg.retire_agent(agent));
        assert!(!reg.is_live_agent(agent));
        assert!(!reg.session_authorizes(session, agent));
        assert_eq!(reg.tab_owner(tab), None);
        assert_eq!(reg.connect(agent), None);
        assert_eq!(reg.issue_tab(agent), None);
        // Partition identity persists for cleanup, and
        // retiring twice is a no-op.
        assert_eq!(reg.partition_of(agent), Some(partition));
        assert!(!reg.retire_agent(agent));
    }
}
