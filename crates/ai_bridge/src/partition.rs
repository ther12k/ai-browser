//! Session/storage partition per agent (#146, ADR-0104).
//!
//! Origin storage and HTTP cache entries are keyed by
//! `(PartitionId, origin)` and reachable only through a
//! live session whose agent owns that partition. The
//! partition is a mandatory, registry-derived parameter
//! — callers never supply it directly and there is no
//! global-store fallback. Cookie jars are partitioned
//! owner-side in `owner_net::PartitionedCookieJars`
//! (shell maps `PartitionId` to its `PartitionKey`).
//!
//! No origin-storage Web API is exposed to pages yet;
//! this is the isolation layer those APIs must sit on.

use std::collections::HashMap;

use crate::identity::{IdentityRegistry, PartitionId, SessionId};

pub const MAX_ORIGIN_ENTRIES: usize = 1024;
pub const MAX_ENTRY_BYTES: usize = 64 * 1024;

/// Partition-scoped origin storage + cache. In-memory
/// only; persistence is #147.
#[derive(Debug, Default)]
pub struct PartitionedStorage {
    origin_storage: HashMap<(PartitionId, String), HashMap<String, String>>,
    cache: HashMap<(PartitionId, String), Vec<u8>>,
}

impl PartitionedStorage {
    pub fn new() -> Self {
        Self::default()
    }

    fn partition_for(registry: &IdentityRegistry, session: SessionId) -> Option<PartitionId> {
        let agent = registry.session_agent(session)?;
        registry.partition_of(agent)
    }

    /// Set an origin-storage entry for the session's
    /// partition. Dead/unknown session: denied.
    pub fn storage_set(
        &mut self,
        registry: &IdentityRegistry,
        session: SessionId,
        origin: &str,
        key: &str,
        value: &str,
    ) -> bool {
        if key.len() + value.len() > MAX_ENTRY_BYTES {
            return false;
        }
        let Some(partition) = Self::partition_for(registry, session) else {
            return false;
        };
        let entries = self
            .origin_storage
            .entry((partition, origin.to_string()))
            .or_default();
        if entries.len() >= MAX_ORIGIN_ENTRIES && !entries.contains_key(key) {
            return false;
        }
        entries.insert(key.to_string(), value.to_string());
        true
    }

    pub fn storage_get(
        &self,
        registry: &IdentityRegistry,
        session: SessionId,
        origin: &str,
        key: &str,
    ) -> Option<&str> {
        let partition = Self::partition_for(registry, session)?;
        self.origin_storage
            .get(&(partition, origin.to_string()))?
            .get(key)
            .map(String::as_str)
    }

    pub fn storage_remove(
        &mut self,
        registry: &IdentityRegistry,
        session: SessionId,
        origin: &str,
        key: &str,
    ) -> bool {
        let Some(partition) = Self::partition_for(registry, session) else {
            return false;
        };
        self.origin_storage
            .get_mut(&(partition, origin.to_string()))
            .is_some_and(|entries| entries.remove(key).is_some())
    }

    /// Cache entry keyed by partition + full URL.
    pub fn cache_put(
        &mut self,
        registry: &IdentityRegistry,
        session: SessionId,
        url: &str,
        body: &[u8],
    ) -> bool {
        if body.len() > MAX_ENTRY_BYTES {
            return false;
        }
        let Some(partition) = Self::partition_for(registry, session) else {
            return false;
        };
        self.cache
            .insert((partition, url.to_string()), body.to_vec());
        true
    }

    pub fn cache_get(
        &self,
        registry: &IdentityRegistry,
        session: SessionId,
        url: &str,
    ) -> Option<&[u8]> {
        let partition = Self::partition_for(registry, session)?;
        self.cache
            .get(&(partition, url.to_string()))
            .map(Vec::as_slice)
    }

    /// Partition teardown (shell-trusted): drop every
    /// storage/cache entry of exactly this partition.
    pub fn clear_partition(&mut self, partition: PartitionId) {
        self.origin_storage.retain(|(p, _), _| *p != partition);
        self.cache.retain(|(p, _), _| *p != partition);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_two_sessions_same_origin_zero_leakage() {
        let mut reg = IdentityRegistry::new().expect("registry");
        let (a1, p1) = reg.register_agent().expect("a1");
        let (a2, _) = reg.register_agent().expect("a2");
        let s1 = reg.connect(a1).expect("s1");
        let s2 = reg.connect(a2).expect("s2");
        let mut store = PartitionedStorage::new();
        let origin = "https://example.test";
        assert!(store.storage_set(&reg, s1, origin, "login", "alice"));
        assert!(store.storage_set(&reg, s2, origin, "login", "bob"));
        assert_eq!(store.storage_get(&reg, s1, origin, "login"), Some("alice"));
        assert_eq!(store.storage_get(&reg, s2, origin, "login"), Some("bob"));
        assert!(store.cache_put(&reg, s1, "https://example.test/x", b"alice-page"));
        assert_eq!(store.cache_get(&reg, s2, "https://example.test/x"), None);
        // Remove in one partition leaves the other intact.
        assert!(store.storage_remove(&reg, s1, origin, "login"));
        assert_eq!(store.storage_get(&reg, s1, origin, "login"), None);
        assert_eq!(store.storage_get(&reg, s2, origin, "login"), Some("bob"));
        // Dead session: no read, no write, no fallback.
        reg.disconnect(s2);
        assert_eq!(store.storage_get(&reg, s2, origin, "login"), None);
        assert!(!store.storage_set(&reg, s2, origin, "login", "mallory"));
        // Reconnect (new session, same partition) sees
        // the partition's data again.
        let s2b = reg.connect(a2).expect("reconnect");
        assert_eq!(store.storage_get(&reg, s2b, origin, "login"), Some("bob"));
        // Teardown drops only that partition.
        store.clear_partition(p1);
        assert_eq!(store.cache_get(&reg, s1, "https://example.test/x"), None);
        assert_eq!(store.storage_get(&reg, s2b, origin, "login"), Some("bob"));
    }
}
