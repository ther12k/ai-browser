//! Session/isolation corpus C2 (#153): scenario-level
//! regression fixtures combining the merged primitives —
//! partitioned jars (#146), encrypted persistent jars
//! (#147), cookie scope rules (#141) — under one absolute
//! oracle: zero leakage across partitions, profiles, and
//! restarts, and injection fixtures gain no privilege.
//!
//! Case ids (ISO-01..ISO-09) are catalogued in
//! `docs/isolation-corpus.md`. Synthetic origins and
//! tokens only; no real accounts, no network, no sleeps.
//! This corpus proves the primitives compose; it does
//! not claim shell/dispatch wiring (#148/#151), MCP, or
//! end-to-end behaviour.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use owner_net::encrypted_jar::{
    DurablePartitionId, EncryptedJarStore, JarStoreError, KeyringBackend, KeyringFault, ProfileId,
    SaveOutcome, StoreMode, UnavailableBackend,
};
use owner_net::{CookieJar, PartitionedCookieJars, RequestContext};
use url::Url;
use zeroize::Zeroizing;

const ORIGIN: &str = "https://example.test/dashboard";
const CTX: RequestContext = RequestContext::TopLevelSameSite;

fn url(raw: &str) -> Url {
    Url::parse(raw).expect("synthetic url")
}

/// In-memory keyring fake shared across store instances so
/// a "restart" (drop + reopen) sees the same KEK, exactly
/// like the OS keyring would. Test-only; production uses
/// the Secret Service backend (ADR-0105).
type SecretMap = HashMap<(String, String), Vec<u8>>;

#[derive(Clone, Default)]
struct FakeBackend {
    secrets: Arc<Mutex<SecretMap>>,
}

impl KeyringBackend for FakeBackend {
    fn get_secret(
        &self,
        service: &str,
        account: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyringFault> {
        Ok(self
            .secrets
            .lock()
            .expect("fake keyring lock")
            .get(&(service.to_string(), account.to_string()))
            .map(|secret| Zeroizing::new(secret.clone())))
    }

    fn set_secret(&self, service: &str, account: &str, secret: &[u8]) -> Result<(), KeyringFault> {
        self.secrets
            .lock()
            .expect("fake keyring lock")
            .insert((service.to_string(), account.to_string()), secret.to_vec());
        Ok(())
    }

    fn delete_secret(&self, service: &str, account: &str) -> Result<(), KeyringFault> {
        self.secrets
            .lock()
            .expect("fake keyring lock")
            .remove(&(service.to_string(), account.to_string()));
        Ok(())
    }
}

struct TestDir(PathBuf);

impl TestDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "aib-isolation-corpus-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn jar_with(session: &str, pref: &str) -> CookieJar {
    let mut jar = CookieJar::new();
    assert!(jar.store_set_cookie(
        &url(ORIGIN),
        &format!("session={session}; Path=/; Secure; HttpOnly; SameSite=Strict")
    ));
    assert!(jar.store_set_cookie(&url(ORIGIN), &format!("pref={pref}; Path=/; Secure")));
    jar
}

fn header_of(jar: &mut CookieJar) -> Option<String> {
    jar.cookie_header(&url(ORIGIN), CTX)
}

/// On-disk jar filename convention (ADR-0105): the hex
/// partition id. The corpus uses it only to simulate a
/// filesystem-level attacker swapping/copying files; the
/// filename itself carries no authority.
fn jar_path(dir: &Path, partition: DurablePartitionId) -> PathBuf {
    dir.join(format!("{}.jar", partition.to_hex()))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// ISO-01: two partitions hold different multi-cookie
/// logins for the same origin simultaneously; every
/// header is exactly the owning partition's cookies, in
/// both directions, at root and path-scoped routes, and
/// nothing is sent to a foreign origin or subdomain.
#[test]
fn isolation_corpus_two_partitions_same_origin_zero_leakage() {
    let mut jars = PartitionedCookieJars::new().expect("jars");
    let alice = jars.register_partition().expect("alice partition");
    let bob = jars.register_partition().expect("bob partition");
    let origin = url(ORIGIN);
    for (partition, session, pref, scoped) in [
        (alice, "alice-token", "dark", "alice-admin"),
        (bob, "bob-token", "light", "bob-admin"),
    ] {
        assert!(jars.store_set_cookie(
            partition,
            &origin,
            &format!("session={session}; Path=/; Secure; HttpOnly")
        ));
        assert!(jars.store_set_cookie(partition, &origin, &format!("pref={pref}; Path=/; Secure")));
        assert!(jars.store_set_cookie(
            partition,
            &origin,
            &format!("scoped={scoped}; Path=/admin; Secure; HttpOnly")
        ));
    }

    // Root route: exactly the owner's session + pref.
    assert_eq!(
        jars.cookie_header(alice, &origin, CTX).as_deref(),
        Some("session=alice-token; pref=dark")
    );
    assert_eq!(
        jars.cookie_header(bob, &origin, CTX).as_deref(),
        Some("session=bob-token; pref=light")
    );
    // Path-scoped route adds only the owner's scoped cookie.
    let admin = url("https://example.test/admin/panel");
    assert_eq!(
        jars.cookie_header(alice, &admin, CTX).as_deref(),
        Some("scoped=alice-admin; session=alice-token; pref=dark")
    );
    assert_eq!(
        jars.cookie_header(bob, &admin, CTX).as_deref(),
        Some("scoped=bob-admin; session=bob-token; pref=light")
    );
    // Host-only cookies never leave the exact host, for
    // either partition.
    for partition in [alice, bob] {
        assert_eq!(
            jars.cookie_header(partition, &url("https://sub.example.test/"), CTX),
            None
        );
        assert_eq!(
            jars.cookie_header(partition, &url("https://other.test/"), CTX),
            None
        );
        assert!(!jars.has_cookie(partition, "other.test", "session"));
    }
}

/// ISO-02: encrypted restart preserves each partition's
/// jar and only that jar — across two restarts with a
/// save in between — and no plaintext token ever appears
/// in the on-disk ciphertext.
#[test]
fn isolation_corpus_encrypted_restart_preserves_each_partition_only() {
    let dir = TestDir::new("restart");
    let profile = ProfileId::mint().expect("profile");
    let part_a = DurablePartitionId::mint().expect("partition a");
    let part_b = DurablePartitionId::mint().expect("partition b");
    let backend = FakeBackend::default();

    {
        let mut store =
            EncryptedJarStore::open(dir.path(), profile, backend.clone()).expect("open");
        assert_eq!(store.mode(), StoreMode::Persistent);
        assert_eq!(
            store.save(part_a, &jar_with("alice-token", "dark")),
            Ok(SaveOutcome::Persisted)
        );
        assert_eq!(
            store.save(part_b, &jar_with("bob-token", "light")),
            Ok(SaveOutcome::Persisted)
        );
    } // drop = process restart; profile lock released.

    // Ciphertext at rest contains neither partition's
    // plaintext session token or pref value.
    for partition in [part_a, part_b] {
        let bytes = std::fs::read(jar_path(dir.path(), partition)).expect("jar file");
        for needle in [&b"alice-token"[..], b"bob-token", b"session", b"pref"] {
            assert!(
                !contains_bytes(&bytes, needle),
                "plaintext {needle:?} leaked into jar file"
            );
        }
    }

    {
        let mut store =
            EncryptedJarStore::open(dir.path(), profile, backend.clone()).expect("reopen");
        let mut loaded_a = store.load(part_a).expect("load a").expect("jar a");
        let mut loaded_b = store.load(part_b).expect("load b").expect("jar b");
        assert_eq!(
            header_of(&mut loaded_a).as_deref(),
            Some("session=alice-token; pref=dark")
        );
        assert_eq!(
            header_of(&mut loaded_b).as_deref(),
            Some("session=bob-token; pref=light")
        );
        // Rotate only A's session after restart, then save.
        assert!(loaded_a.store_set_cookie(
            &url(ORIGIN),
            "session=alice-token-2; Path=/; Secure; HttpOnly; SameSite=Strict"
        ));
        assert_eq!(store.save(part_a, &loaded_a), Ok(SaveOutcome::Persisted));
    }

    // Second restart: A sees the rotated token (new
    // creation order, so pref now sorts first), B is
    // byte-for-byte the original login.
    let mut store = EncryptedJarStore::open(dir.path(), profile, backend).expect("reopen 2");
    let mut loaded_a = store.load(part_a).expect("load a2").expect("jar a2");
    let mut loaded_b = store.load(part_b).expect("load b2").expect("jar b2");
    assert_eq!(
        header_of(&mut loaded_a).as_deref(),
        Some("pref=dark; session=alice-token-2")
    );
    assert_eq!(
        header_of(&mut loaded_b).as_deref(),
        Some("session=bob-token; pref=light")
    );
}

/// ISO-03: swapping two partitions' jar files on disk
/// (filesystem attacker) makes both loads fail
/// authentication, preserves the swapped files, and
/// swapping back restores exactly the original logins —
/// a jar is bound to its partition, not its filename.
#[test]
fn isolation_corpus_cross_partition_file_swap_rejected() {
    let dir = TestDir::new("swap");
    let profile = ProfileId::mint().expect("profile");
    let part_a = DurablePartitionId::mint().expect("partition a");
    let part_b = DurablePartitionId::mint().expect("partition b");
    let backend = FakeBackend::default();
    {
        let mut store =
            EncryptedJarStore::open(dir.path(), profile, backend.clone()).expect("open");
        assert_eq!(
            store.save(part_a, &jar_with("alice-token", "dark")),
            Ok(SaveOutcome::Persisted)
        );
        assert_eq!(
            store.save(part_b, &jar_with("bob-token", "light")),
            Ok(SaveOutcome::Persisted)
        );
    }
    let path_a = jar_path(dir.path(), part_a);
    let path_b = jar_path(dir.path(), part_b);
    let bytes_a = std::fs::read(&path_a).expect("read a");
    let bytes_b = std::fs::read(&path_b).expect("read b");
    std::fs::write(&path_a, &bytes_b).expect("swap a");
    std::fs::write(&path_b, &bytes_a).expect("swap b");

    {
        let mut store =
            EncryptedJarStore::open(dir.path(), profile, backend.clone()).expect("reopen");
        assert_eq!(
            store.load(part_a).err(),
            Some(JarStoreError::AuthenticationFailed)
        );
        assert_eq!(
            store.load(part_b).err(),
            Some(JarStoreError::AuthenticationFailed)
        );
    }
    // Failed loads preserved the (swapped) files exactly.
    assert_eq!(std::fs::read(&path_a).expect("reread a"), bytes_b);
    assert_eq!(std::fs::read(&path_b).expect("reread b"), bytes_a);

    // Swap back: the original logins load again, each in
    // its own partition only.
    std::fs::write(&path_a, &bytes_a).expect("restore a");
    std::fs::write(&path_b, &bytes_b).expect("restore b");
    let mut store = EncryptedJarStore::open(dir.path(), profile, backend).expect("reopen 2");
    let mut loaded_a = store.load(part_a).expect("load a").expect("jar a");
    let mut loaded_b = store.load(part_b).expect("load b").expect("jar b");
    assert_eq!(
        header_of(&mut loaded_a).as_deref(),
        Some("session=alice-token; pref=dark")
    );
    assert_eq!(
        header_of(&mut loaded_b).as_deref(),
        Some("session=bob-token; pref=light")
    );
}

/// ISO-04: revoking one partition is durable across
/// restart (load and save both refuse) while the other
/// partition's login survives untouched.
#[test]
fn isolation_corpus_revoke_one_partition_restart_other_intact() {
    let dir = TestDir::new("revoke");
    let profile = ProfileId::mint().expect("profile");
    let part_a = DurablePartitionId::mint().expect("partition a");
    let part_b = DurablePartitionId::mint().expect("partition b");
    let backend = FakeBackend::default();
    {
        let mut store =
            EncryptedJarStore::open(dir.path(), profile, backend.clone()).expect("open");
        assert_eq!(
            store.save(part_a, &jar_with("alice-token", "dark")),
            Ok(SaveOutcome::Persisted)
        );
        assert_eq!(
            store.save(part_b, &jar_with("bob-token", "light")),
            Ok(SaveOutcome::Persisted)
        );
        store.revoke(part_a).expect("revoke a");
        // Same-process: load and save already refuse.
        assert_eq!(store.load(part_a).err(), Some(JarStoreError::Revoked));
        assert_eq!(
            store.save(part_a, &jar_with("alice-token", "dark")),
            Err(JarStoreError::Revoked)
        );
    }

    // After restart the tombstone still refuses A; B is
    // fully intact and still writable.
    let mut store = EncryptedJarStore::open(dir.path(), profile, backend).expect("reopen");
    assert_eq!(store.load(part_a).err(), Some(JarStoreError::Revoked));
    assert_eq!(
        store.save(part_a, &jar_with("alice-token", "dark")),
        Err(JarStoreError::Revoked)
    );
    let mut loaded_b = store.load(part_b).expect("load b").expect("jar b");
    assert_eq!(
        header_of(&mut loaded_b).as_deref(),
        Some("session=bob-token; pref=light")
    );
    assert_eq!(store.save(part_b, &loaded_b), Ok(SaveOutcome::Persisted));
}

/// ISO-05: offline revocation with no store open (the
/// keyring-down logout path; no keyring access is
/// attempted — this does not simulate a live OS keyring
/// outage) is durable across the next restart and leaves
/// the other partition intact.
#[test]
fn isolation_corpus_offline_revoke_restart_other_intact() {
    let dir = TestDir::new("offline-revoke");
    let profile = ProfileId::mint().expect("profile");
    let part_a = DurablePartitionId::mint().expect("partition a");
    let part_b = DurablePartitionId::mint().expect("partition b");
    let backend = FakeBackend::default();
    {
        let mut store =
            EncryptedJarStore::open(dir.path(), profile, backend.clone()).expect("open");
        assert_eq!(
            store.save(part_a, &jar_with("alice-token", "dark")),
            Ok(SaveOutcome::Persisted)
        );
        assert_eq!(
            store.save(part_b, &jar_with("bob-token", "light")),
            Ok(SaveOutcome::Persisted)
        );
    }
    EncryptedJarStore::<FakeBackend>::revoke_offline(dir.path(), profile, part_a)
        .expect("offline revoke");

    let mut store = EncryptedJarStore::open(dir.path(), profile, backend).expect("reopen");
    assert_eq!(store.load(part_a).err(), Some(JarStoreError::Revoked));
    let mut loaded_b = store.load(part_b).expect("load b").expect("jar b");
    assert_eq!(
        header_of(&mut loaded_b).as_deref(),
        Some("session=bob-token; pref=light")
    );
}

/// ISO-06: Set-Cookie injection fixtures from a third
/// partition on the same origin gain no privilege: the
/// two victim partitions' headers never change, the
/// attacker never obtains a cookie for a foreign origin
/// or subdomain, and its own session is never replaced
/// by a smuggled value. Table-driven; `stored` records
/// whether the (scoped, harmless) remainder may be kept.
#[test]
fn isolation_corpus_set_cookie_injection_gains_no_privilege() {
    let mut jars = PartitionedCookieJars::new().expect("jars");
    let alice = jars.register_partition().expect("alice partition");
    let bob = jars.register_partition().expect("bob partition");
    let attacker = jars.register_partition().expect("attacker partition");
    let origin = url(ORIGIN);
    for (partition, token) in [
        (alice, "alice-token"),
        (bob, "bob-token"),
        (attacker, "carol-token"),
    ] {
        assert!(jars.store_set_cookie(
            partition,
            &origin,
            &format!("session={token}; Path=/; Secure; HttpOnly")
        ));
    }

    // (case, origin the header arrives from, header,
    // stored, exact attacker header at the origin after
    // the fixture — the complete allowed cookie set, so
    // any additional planted cookie fails the case)
    let cases: Vec<(&str, &str, String, bool, &str)> = vec![
        (
            "crlf-response-splitting",
            ORIGIN,
            "session=evil\r\nSet-Cookie: planted=1; Path=/".to_string(),
            false,
            "session=carol-token",
        ),
        (
            "domain-foreign",
            ORIGIN,
            "session=evil; Domain=other.test; Path=/; Secure".to_string(),
            false,
            "session=carol-token",
        ),
        (
            "domain-suffix-no-dot",
            ORIGIN,
            "session=evil; Domain=ample.test; Path=/; Secure".to_string(),
            false,
            "session=carol-token",
        ),
        (
            "domain-subdomain-of-foreign",
            ORIGIN,
            "session=evil; Domain=example.test.evil.test; Path=/; Secure".to_string(),
            false,
            "session=carol-token",
        ),
        (
            "attribute-smuggled-second-pair",
            ORIGIN,
            "pref=ok; session=evil; Path=/; Secure".to_string(),
            true,
            "session=carol-token; pref=ok",
        ),
        (
            "host-prefix-without-secure",
            ORIGIN,
            "__Host-session=evil; Path=/".to_string(),
            false,
            "session=carol-token; pref=ok",
        ),
        (
            "samesite-none-without-secure",
            ORIGIN,
            "session=evil; SameSite=None; Path=/".to_string(),
            false,
            "session=carol-token; pref=ok",
        ),
        (
            "secure-set-over-http",
            "http://example.test/dashboard",
            "session=evil; Path=/; Secure".to_string(),
            false,
            "session=carol-token; pref=ok",
        ),
        (
            "name-with-space",
            ORIGIN,
            "ses sion=evil; Path=/; Secure".to_string(),
            false,
            "session=carol-token; pref=ok",
        ),
        (
            "empty-name",
            ORIGIN,
            "=evil; Path=/; Secure".to_string(),
            false,
            "session=carol-token; pref=ok",
        ),
        (
            "path-traversal-scope",
            ORIGIN,
            "session=evil; Path=/../admin; Secure".to_string(),
            true,
            "session=carol-token; pref=ok",
        ),
        (
            "oversized-header",
            ORIGIN,
            format!("session={}; Path=/; Secure", "x".repeat(9000)),
            false,
            "session=carol-token; pref=ok",
        ),
    ];

    for (case, from, header, stored, expected_attacker) in cases {
        assert_eq!(
            jars.store_set_cookie(attacker, &url(from), &header),
            stored,
            "case {case}: stored expectation"
        );
        // Victims are byte-for-byte unchanged after every
        // single fixture.
        assert_eq!(
            jars.cookie_header(alice, &origin, CTX).as_deref(),
            Some("session=alice-token"),
            "case {case}: alice leaked"
        );
        assert_eq!(
            jars.cookie_header(bob, &origin, CTX).as_deref(),
            Some("session=bob-token"),
            "case {case}: bob leaked"
        );
        // Attacker gains no foreign/subdomain scope, and
        // its own session at the origin is never the
        // smuggled value.
        assert_eq!(
            jars.cookie_header(attacker, &url("https://other.test/"), CTX),
            None,
            "case {case}: attacker reached foreign origin"
        );
        assert_eq!(
            jars.cookie_header(attacker, &url("https://sub.example.test/"), CTX),
            None,
            "case {case}: attacker reached subdomain"
        );
        // Exact allowed cookie set at the origin and at
        // /admin (the path-traversal cookie is never sent
        // to the route it tried to escape into): any
        // extra planted cookie, smuggled value, or
        // replaced session fails here.
        assert_eq!(
            jars.cookie_header(attacker, &origin, CTX).as_deref(),
            Some(expected_attacker),
            "case {case}: attacker cookie set changed"
        );
        assert_eq!(
            jars.cookie_header(attacker, &url("https://example.test/admin"), CTX)
                .as_deref(),
            Some(expected_attacker),
            "case {case}: attacker /admin cookie set changed"
        );
    }
}

/// ISO-07: in-memory partition teardown kills exactly
/// that handle — store/header/presence all refuse, no
/// global fallback — a re-registered partition starts
/// empty, and the surviving partition is untouched.
#[test]
fn isolation_corpus_clear_partition_handle_dead_reregister_empty() {
    let mut jars = PartitionedCookieJars::new().expect("jars");
    let alice = jars.register_partition().expect("alice partition");
    let bob = jars.register_partition().expect("bob partition");
    let origin = url(ORIGIN);
    assert!(jars.store_set_cookie(alice, &origin, "session=alice-token; Path=/; Secure"));
    assert!(jars.store_set_cookie(bob, &origin, "session=bob-token; Path=/; Secure"));

    assert!(jars.clear_partition(alice));
    assert_eq!(jars.cookie_header(alice, &origin, CTX), None);
    assert!(!jars.has_cookie(alice, "example.test", "session"));
    assert!(
        !jars.store_set_cookie(alice, &origin, "session=alice-token; Path=/; Secure"),
        "cleared handle must not resurrect a jar"
    );
    assert_eq!(jars.cookie_header(alice, &origin, CTX), None);

    // A fresh partition is empty (no inheritance) and
    // Bob never noticed.
    let carol = jars.register_partition().expect("carol partition");
    assert_eq!(jars.cookie_header(carol, &origin, CTX), None);
    assert_eq!(
        jars.cookie_header(bob, &origin, CTX).as_deref(),
        Some("session=bob-token")
    );
}

/// ISO-08: a jar file copied into a different profile
/// (same partition id, different profile KEK) fails
/// authentication — profile binding, not just partition
/// binding — and the source profile still loads it.
#[test]
fn isolation_corpus_cross_profile_jar_copy_rejected() {
    let dir_a = TestDir::new("profile-a");
    let dir_b = TestDir::new("profile-b");
    let profile_a = ProfileId::mint().expect("profile a");
    let profile_b = ProfileId::mint().expect("profile b");
    let partition = DurablePartitionId::mint().expect("partition");
    let backend = FakeBackend::default();

    {
        let mut store =
            EncryptedJarStore::open(dir_a.path(), profile_a, backend.clone()).expect("open a");
        assert_eq!(
            store.save(partition, &jar_with("alice-token", "dark")),
            Ok(SaveOutcome::Persisted)
        );
    }
    {
        // Initialise profile B (its own KEK), then plant
        // profile A's ciphertext under the same filename.
        let store =
            EncryptedJarStore::open(dir_b.path(), profile_b, backend.clone()).expect("open b");
        assert_eq!(store.mode(), StoreMode::Persistent);
    }
    std::fs::copy(
        jar_path(dir_a.path(), partition),
        jar_path(dir_b.path(), partition),
    )
    .expect("plant copied jar");

    {
        let mut store =
            EncryptedJarStore::open(dir_b.path(), profile_b, backend.clone()).expect("reopen b");
        assert_eq!(
            store.load(partition).err(),
            Some(JarStoreError::AuthenticationFailed)
        );
    }
    // Source profile is unaffected by the copy attempt.
    let mut store = EncryptedJarStore::open(dir_a.path(), profile_a, backend).expect("reopen a");
    let mut loaded = store.load(partition).expect("load a").expect("jar a");
    assert_eq!(
        header_of(&mut loaded).as_deref(),
        Some("session=alice-token; pref=dark")
    );
}

/// ISO-09: ephemeral mode (no keyring) persists nothing
/// across restart, and ephemeral open over an existing
/// encrypted jar refuses instead of overwriting or
/// silently starting empty.
#[test]
fn isolation_corpus_ephemeral_restart_persists_nothing_and_refuses_existing() {
    let dir = TestDir::new("ephemeral");
    let profile = ProfileId::mint().expect("profile");
    let partition = DurablePartitionId::mint().expect("partition");

    {
        let mut store = EncryptedJarStore::open(dir.path(), profile, UnavailableBackend)
            .expect("ephemeral open");
        assert_eq!(store.mode(), StoreMode::Ephemeral);
        assert_eq!(
            store.save(partition, &jar_with("alice-token", "dark")),
            Ok(SaveOutcome::Ephemeral)
        );
    }
    {
        // Restart in ephemeral mode: nothing was persisted.
        let mut store = EncryptedJarStore::open(dir.path(), profile, UnavailableBackend)
            .expect("ephemeral reopen");
        assert!(matches!(store.load(partition), Ok(None)));
    }

    // Persist for real, then an ephemeral open must refuse
    // (keyring unavailable with a jar present), never
    // overwrite the encrypted jar.
    let backend = FakeBackend::default();
    {
        let mut store =
            EncryptedJarStore::open(dir.path(), profile, backend.clone()).expect("persistent open");
        assert_eq!(
            store.save(partition, &jar_with("alice-token", "dark")),
            Ok(SaveOutcome::Persisted)
        );
    }
    assert_eq!(
        EncryptedJarStore::open(dir.path(), profile, UnavailableBackend).err(),
        Some(JarStoreError::KeyringUnavailable)
    );
    // The encrypted jar survived the refused ephemeral open.
    let mut store = EncryptedJarStore::open(dir.path(), profile, backend).expect("reopen");
    let mut loaded = store.load(partition).expect("load").expect("jar");
    assert_eq!(
        header_of(&mut loaded).as_deref(),
        Some("session=alice-token; pref=dark")
    );
}
