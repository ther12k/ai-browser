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
/// Aggregate per-partition budget: total retained
/// bytes (origin + key + value / URL + body) and total
/// entries across all origins and cache.
pub const MAX_PARTITION_BYTES: usize = 1024 * 1024;
pub const MAX_PARTITION_ENTRIES: usize = 4096;

/// Canonical origin identity: parsed http(s) URL origin
/// serialization (scheme/host/port normalized by the
/// URL parser). Raw strings never establish authority.
fn canonical_origin(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

fn canonical_url(raw: &str) -> Option<String> {
    let mut url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    url.set_fragment(None);
    Some(url.to_string())
}

/// Partition-scoped origin storage + cache. In-memory
/// only; persistence is #147.
#[derive(Debug, Default)]
pub struct PartitionedStorage {
    origin_storage: HashMap<(PartitionId, String), HashMap<String, String>>,
    cache: HashMap<(PartitionId, String), Vec<u8>>,
    usage_bytes: HashMap<PartitionId, usize>,
    usage_entries: HashMap<PartitionId, usize>,
}

impl PartitionedStorage {
    fn charge(&mut self, partition: PartitionId, delta_bytes: i64, delta_entries: i64) -> bool {
        let bytes = self.usage_bytes.get(&partition).copied().unwrap_or(0) as i64 + delta_bytes;
        let entries =
            self.usage_entries.get(&partition).copied().unwrap_or(0) as i64 + delta_entries;
        if bytes < 0
            || entries < 0
            || bytes as usize > MAX_PARTITION_BYTES
            || entries as usize > MAX_PARTITION_ENTRIES
        {
            return false;
        }
        self.usage_bytes.insert(partition, bytes as usize);
        self.usage_entries.insert(partition, entries as usize);
        true
    }

    pub fn partition_usage(&self, partition: PartitionId) -> (usize, usize) {
        (
            self.usage_bytes.get(&partition).copied().unwrap_or(0),
            self.usage_entries.get(&partition).copied().unwrap_or(0),
        )
    }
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
        let Some(origin) = canonical_origin(origin) else {
            return false;
        };
        let old_len = self
            .origin_storage
            .get(&(partition, origin.clone()))
            .and_then(|e| e.get(key))
            .map(|v| origin.len() + key.len() + v.len());
        let new_len = origin.len() + key.len() + value.len();
        let (delta_bytes, delta_entries) = match old_len {
            Some(old) => (new_len as i64 - old as i64, 0),
            None => (new_len as i64, 1),
        };
        let origin_full = self
            .origin_storage
            .get(&(partition, origin.clone()))
            .is_some_and(|e| e.len() >= MAX_ORIGIN_ENTRIES && !e.contains_key(key));
        if origin_full || !self.charge(partition, delta_bytes, delta_entries) {
            return false;
        }
        self.origin_storage
            .entry((partition, origin))
            .or_default()
            .insert(key.to_string(), value.to_string());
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
        let origin = canonical_origin(origin)?;
        self.origin_storage
            .get(&(partition, origin))?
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
        let Some(origin) = canonical_origin(origin) else {
            return false;
        };
        let removed = self
            .origin_storage
            .get_mut(&(partition, origin.clone()))
            .and_then(|entries| entries.remove(key));
        match removed {
            Some(value) => {
                // Delete the empty bucket so churn cannot
                // accumulate unaccounted retained keys.
                if self
                    .origin_storage
                    .get(&(partition, origin.clone()))
                    .is_some_and(|e| e.is_empty())
                {
                    self.origin_storage.remove(&(partition, origin.clone()));
                }
                let len = (origin.len() + key.len() + value.len()) as i64;
                self.charge(partition, -len, -1);
                true
            }
            None => false,
        }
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
        let Some(url) = canonical_url(url) else {
            return false;
        };
        let old_len = self
            .cache
            .get(&(partition, url.clone()))
            .map(|b| url.len() + b.len());
        let new_len = url.len() + body.len();
        let (delta_bytes, delta_entries) = match old_len {
            Some(old) => (new_len as i64 - old as i64, 0),
            None => (new_len as i64, 1),
        };
        if !self.charge(partition, delta_bytes, delta_entries) {
            return false;
        }
        self.cache.insert((partition, url), body.to_vec());
        true
    }

    pub fn cache_get(
        &self,
        registry: &IdentityRegistry,
        session: SessionId,
        url: &str,
    ) -> Option<&[u8]> {
        let partition = Self::partition_for(registry, session)?;
        let url = canonical_url(url)?;
        self.cache.get(&(partition, url)).map(Vec::as_slice)
    }

    /// Partition teardown (shell-trusted): drop every
    /// storage/cache entry of exactly this partition.
    pub fn clear_partition(&mut self, partition: PartitionId) {
        self.origin_storage.retain(|(p, _), _| *p != partition);
        self.cache.retain(|(p, _), _| *p != partition);
        self.usage_bytes.remove(&partition);
        self.usage_entries.remove(&partition);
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
    #[test]
    fn partition_aggregate_budget_and_canonical_origin() {
        let mut reg = IdentityRegistry::new().expect("registry");
        let (a1, p1) = reg.register_agent().expect("a1");
        let s1 = reg.connect(a1).expect("s1");
        let mut store = PartitionedStorage::new();
        // Canonical: case/port/fragment variants same origin.
        assert!(store.storage_set(&reg, s1, "HTTPS://EXAMPLE.test:443/path", "k", "v"));
        assert_eq!(
            store.storage_get(&reg, s1, "https://example.test", "k"),
            Some("v")
        );
        // Non-http(s) / unparseable origins denied.
        assert!(!store.storage_set(&reg, s1, "file:///etc", "k", "v"));
        assert!(!store.storage_set(&reg, s1, "not a url", "k", "v"));
        // Aggregate budget: fill near cap, next write denied,
        // usage accounting explicit, remove frees budget.
        let big = "x".repeat(MAX_ENTRY_BYTES - 100);
        let mut written = 0;
        for i in 0..64 {
            if store.storage_set(&reg, s1, "https://example.test", &format!("big{i}"), &big) {
                written += 1;
            }
        }
        assert!(written > 0 && written < 64, "written={written}");
        let (bytes, entries) = store.partition_usage(p1);
        assert!(bytes <= MAX_PARTITION_BYTES, "bytes={bytes}");
        assert!(entries <= MAX_PARTITION_ENTRIES);
        assert!(store.storage_remove(&reg, s1, "https://example.test", "big0"));
        assert!(store.partition_usage(p1).0 < bytes);
    }
    #[test]
    fn partition_churn_accounting_storage_and_cache() {
        let mut reg = IdentityRegistry::new().expect("registry");
        let (a1, p1) = reg.register_agent().expect("a1");
        let s1 = reg.connect(a1).expect("s1");
        let mut store = PartitionedStorage::new();
        for i in 0..200 {
            let origin = format!("https://host{i}.example.test");
            assert!(store.storage_set(&reg, s1, &origin, "k", "v"));
            assert!(store.storage_remove(&reg, s1, &origin, "k"));
        }
        assert_eq!(store.partition_usage(p1), (0, 0));
        assert!(store.origin_storage.is_empty());
        for i in 0..100 {
            assert!(store.cache_put(&reg, s1, &format!("https://example.test/{i}"), b"body"));
        }
        let (bytes, entries) = store.partition_usage(p1);
        assert_eq!(entries, 100);
        assert!(bytes > 0 && bytes <= MAX_PARTITION_BYTES);
        store.clear_partition(p1);
        assert_eq!(store.partition_usage(p1), (0, 0));
        assert!(store.cache.is_empty());
    }
}
