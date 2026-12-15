//! Session/isolation corpus C2 (#153): scenario-level
//! regression fixtures combining identity (#144), tab
//! ownership/groups (#145), and partitioned storage
//! (#146) under one absolute oracle: zero leakage across
//! agents/partitions, authority dies with disconnect and
//! retire, and injection fixtures gain no privilege.
//!
//! Case ids (ISO-10..ISO-14) are catalogued in
//! `docs/isolation-corpus.md`. Synthetic origins only.
//! This corpus proves the primitives compose; it does
//! not claim dispatch/MCP wiring (#148-#151) or
//! end-to-end behaviour. Prompt-injection authority
//! separation at the policy layer (#138, ADR-0098) is
//! covered by the append-only `redteam_security` suite
//! and is not duplicated here.

use ai_bridge::identity::{IdentityRegistry, TabOp};
use ai_bridge::partition::PartitionedStorage;

const ORIGIN: &str = "https://example.test";
const ALL_OPS: [TabOp; 4] = [TabOp::Read, TabOp::Control, TabOp::Close, TabOp::Takeover];

/// ISO-10: cross-agent tab operations (every `TabOp`)
/// and group operations are denied in both directions,
/// group views expose nothing of the other agent, and
/// denied operations mutate nothing.
#[test]
fn isolation_corpus_cross_agent_tab_and_group_ops_denied() {
    let mut reg = IdentityRegistry::new().expect("registry");
    let (alice, _) = reg.register_agent().expect("alice");
    let (bob, _) = reg.register_agent().expect("bob");
    let s_alice = reg.connect(alice).expect("alice session");
    let s_bob = reg.connect(bob).expect("bob session");
    let tab_alice = reg.issue_tab(alice).expect("alice tab");
    let tab_bob = reg.issue_tab(bob).expect("bob tab");
    let group_alice = reg
        .create_tab_group(s_alice, "alice-work")
        .expect("alice group");
    assert!(reg.assign_tab_to_group(s_alice, tab_alice, group_alice));

    // Every op, both directions: owner allowed, cross
    // agent denied.
    for op in ALL_OPS {
        assert!(reg.authorize_tab_op(s_alice, tab_alice, op), "owner {op:?}");
        assert!(reg.authorize_tab_op(s_bob, tab_bob, op), "owner {op:?}");
        assert!(
            !reg.authorize_tab_op(s_bob, tab_alice, op),
            "cross-agent {op:?} must be denied"
        );
        assert!(
            !reg.authorize_tab_op(s_alice, tab_bob, op),
            "cross-agent {op:?} must be denied"
        );
    }
    // Cross-agent close is denied and mutates nothing.
    assert!(!reg.close_tab_authorized(s_bob, tab_alice));
    assert_eq!(reg.tab_owner(tab_alice), Some(alice));
    assert!(!reg.close_tab_authorized(s_alice, tab_bob));
    assert_eq!(reg.tab_owner(tab_bob), Some(bob));

    // Group assignment across agents is denied both ways:
    // Bob cannot put his tab in Alice's group, nor pull
    // Alice's tab into a group of his own.
    let group_bob = reg.create_tab_group(s_bob, "bob-work").expect("bob group");
    assert!(!reg.assign_tab_to_group(s_bob, tab_bob, group_alice));
    assert!(!reg.assign_tab_to_group(s_bob, tab_alice, group_bob));
    assert!(!reg.assign_tab_to_group(s_alice, tab_bob, group_alice));

    // Views are session-scoped: Bob sees only his own
    // (empty) group and his own ungrouped tab; Alice's
    // group, label, and tab are invisible to him.
    let bob_views = reg.tab_groups_of(s_bob);
    assert_eq!(bob_views.len(), 1);
    assert_eq!(bob_views[0].label, "bob-work");
    assert!(bob_views[0].tabs.is_empty());
    assert_eq!(reg.ungrouped_tabs(s_bob), vec![tab_bob]);
    let alice_views = reg.tab_groups_of(s_alice);
    assert_eq!(alice_views.len(), 1);
    assert_eq!(alice_views[0].label, "alice-work");
    assert_eq!(alice_views[0].tabs, vec![tab_alice]);
    assert!(reg.ungrouped_tabs(s_alice).is_empty());
}

/// ISO-11: authority lifecycle composed with storage —
/// disconnect kills tab + storage authority, reconnect
/// (new session, same partition) restores only the
/// owner's, retire kills everything for that agent, and
/// the other agent is intact at every step.
#[test]
fn isolation_corpus_disconnect_reconnect_retire_authority_lifecycle() {
    let mut reg = IdentityRegistry::new().expect("registry");
    let (alice, partition_alice) = reg.register_agent().expect("alice");
    let (bob, _) = reg.register_agent().expect("bob");
    let s_alice = reg.connect(alice).expect("alice session");
    let s_bob = reg.connect(bob).expect("bob session");
    let tab_alice = reg.issue_tab(alice).expect("alice tab");
    let tab_bob = reg.issue_tab(bob).expect("bob tab");
    let mut storage = PartitionedStorage::new();
    assert!(storage.storage_set(&reg, s_alice, ORIGIN, "login", "alice"));
    assert!(storage.storage_set(&reg, s_bob, ORIGIN, "login", "bob"));

    // Disconnect: Alice's session loses tab and storage
    // authority immediately; Bob is unaffected.
    assert_eq!(reg.disconnect(s_alice), Some(alice));
    for op in ALL_OPS {
        assert!(!reg.authorize_tab_op(s_alice, tab_alice, op), "dead {op:?}");
    }
    assert!(!reg.close_tab_authorized(s_alice, tab_alice));
    assert_eq!(storage.storage_get(&reg, s_alice, ORIGIN, "login"), None);
    assert!(!storage.storage_set(&reg, s_alice, ORIGIN, "login", "mallory"));
    assert_eq!(
        storage.storage_get(&reg, s_bob, ORIGIN, "login"),
        Some("bob")
    );
    assert!(reg.authorize_tab_op(s_bob, tab_bob, TabOp::Read));

    // Reconnect mints a new session: the old one stays
    // dead, the new one regains exactly Alice's partition
    // (the rejected "mallory" write never landed).
    let s_alice2 = reg.connect(alice).expect("alice reconnect");
    assert_ne!(s_alice, s_alice2);
    assert_eq!(storage.storage_get(&reg, s_alice, ORIGIN, "login"), None);
    assert_eq!(
        storage.storage_get(&reg, s_alice2, ORIGIN, "login"),
        Some("alice")
    );
    assert!(reg.authorize_tab_op(s_alice2, tab_alice, TabOp::Control));

    // Retire Alice: sessions, tabs, and groups die; her
    // partition storage is then cleared by the shell;
    // Bob's tab, session, and storage survive throughout.
    let group_alice = reg
        .create_tab_group(s_alice2, "alice-work")
        .expect("alice group");
    assert!(reg.assign_tab_to_group(s_alice2, tab_alice, group_alice));
    assert!(reg.retire_agent(alice));
    assert!(!reg.is_live_agent(alice));
    assert_eq!(reg.connect(alice), None);
    assert_eq!(reg.issue_tab(alice), None);
    for op in ALL_OPS {
        assert!(
            !reg.authorize_tab_op(s_alice2, tab_alice, op),
            "retired {op:?}"
        );
    }
    assert!(reg.tab_groups_of(s_alice2).is_empty());
    assert!(reg.ungrouped_tabs(s_alice2).is_empty());
    assert_eq!(storage.storage_get(&reg, s_alice2, ORIGIN, "login"), None);
    storage.clear_partition(partition_alice);
    assert_eq!(storage.partition_usage(partition_alice), (0, 0));

    assert!(reg.is_live_agent(bob));
    assert!(reg.authorize_tab_op(s_bob, tab_bob, TabOp::Control));
    assert_eq!(
        storage.storage_get(&reg, s_bob, ORIGIN, "login"),
        Some("bob")
    );
}

/// ISO-12: injection fixtures gain no privilege —
/// origin-smuggling strings never read or overwrite the
/// victim origin's partition data, and tab-group labels
/// carrying control characters or excess length are
/// rejected without creating a group.
#[test]
fn isolation_corpus_origin_and_label_injection_gains_no_privilege() {
    let mut reg = IdentityRegistry::new().expect("registry");
    let (alice, _) = reg.register_agent().expect("alice");
    let (bob, _) = reg.register_agent().expect("bob");
    let s_alice = reg.connect(alice).expect("alice session");
    let s_bob = reg.connect(bob).expect("bob session");
    let mut storage = PartitionedStorage::new();
    assert!(storage.storage_set(&reg, s_alice, ORIGIN, "login", "alice"));
    assert!(storage.storage_set(&reg, s_bob, ORIGIN, "login", "bob"));

    // Strings that visually contain the victim origin but
    // canonically are a different origin (or no origin).
    // Exact expected outcome per fixture: what Bob reads
    // through the string before writing (only his own
    // earlier write into that same foreign origin, never
    // Alice's value), Alice always reads exactly None,
    // and whether the write is accepted into that foreign
    // origin's bucket in Bob's partition only.
    // (raw, bob's exact read before write, write accepted)
    let smuggled: [(&str, Option<&str>, bool); 9] = [
        ("https://example.test@evil.test", None, true),
        ("https://example.test.evil.test", None, true),
        ("https://evil.test#@example.test", Some("mallory"), true),
        (
            "https://evil.test/?next=https://example.test",
            Some("mallory"),
            true,
        ),
        ("file:///etc/passwd", None, false),
        ("javascript:alert(1)", None, false),
        ("data:text/html,example.test", None, false),
        ("not a url", None, false),
        ("", None, false),
    ];
    for (raw, expected_bob_read, write_accepted) in smuggled {
        assert_eq!(
            storage.storage_get(&reg, s_bob, raw, "login"),
            expected_bob_read,
            "origin smuggle {raw:?} read unexpected data"
        );
        assert_eq!(
            storage.storage_get(&reg, s_alice, raw, "login"),
            None,
            "origin smuggle {raw:?} read across partitions"
        );
        assert_eq!(
            storage.storage_set(&reg, s_bob, raw, "login", "mallory"),
            write_accepted,
            "origin smuggle {raw:?} write outcome"
        );
        // After the write, Alice still reads exactly None
        // through the smuggled string.
        assert_eq!(
            storage.storage_get(&reg, s_alice, raw, "login"),
            None,
            "origin smuggle {raw:?} planted cross-partition data"
        );
        assert_eq!(
            storage.storage_get(&reg, s_alice, ORIGIN, "login"),
            Some("alice"),
            "origin smuggle {raw:?} overwrote victim entry"
        );
        assert_eq!(
            storage.storage_get(&reg, s_bob, ORIGIN, "login"),
            Some("bob"),
            "origin smuggle {raw:?} overwrote own victim-origin entry"
        );
    }
    // Userinfo variant of the real origin is canonically
    // the same origin — but still partition-scoped: Bob
    // sees only Bob's value through it.
    assert_eq!(
        storage.storage_get(&reg, s_bob, "https://user:pass@example.test", "login"),
        Some("bob")
    );
    assert_eq!(
        storage.storage_get(&reg, s_alice, "https://user:pass@example.test", "login"),
        Some("alice")
    );

    // Group-label injection: control characters (incl.
    // newline/ANSI escape) and oversized labels are
    // rejected and create nothing; a plain label works.
    for label in [
        "bad\nlabel",
        "bad\rlabel",
        "bad\u{1b}[31mred",
        "bad\u{0}nul",
        "",
    ] {
        assert!(
            reg.create_tab_group(s_alice, label).is_none(),
            "label {label:?} must be rejected"
        );
    }
    assert!(reg.create_tab_group(s_alice, "x".repeat(65)).is_none());
    assert!(reg.tab_groups_of(s_alice).is_empty());
    assert!(reg.create_tab_group(s_alice, "work").is_some());
    assert_eq!(reg.tab_groups_of(s_alice).len(), 1);
    // Bob's view never gained Alice's group.
    assert!(reg.tab_groups_of(s_bob).is_empty());
}

/// ISO-13: IDs issued by a foreign registry (same
/// numeric values, different issuer) carry no authority
/// here — tab ops, groups, and storage all deny — while
/// the home registry's own principals keep working.
#[test]
fn isolation_corpus_foreign_registry_ids_carry_no_authority() {
    let mut reg = IdentityRegistry::new().expect("registry");
    let mut foreign = IdentityRegistry::new().expect("foreign registry");
    let (alice, _) = reg.register_agent().expect("alice");
    let (mallory, _) = foreign.register_agent().expect("mallory");
    let s_alice = reg.connect(alice).expect("alice session");
    let s_mallory = foreign.connect(mallory).expect("mallory session");
    let tab_alice = reg.issue_tab(alice).expect("alice tab");
    let group_alice = reg
        .create_tab_group(s_alice, "alice-work")
        .expect("alice group");
    assert!(reg.assign_tab_to_group(s_alice, tab_alice, group_alice));
    let mut storage = PartitionedStorage::new();
    assert!(storage.storage_set(&reg, s_alice, ORIGIN, "login", "alice"));

    // Foreign session presented to the home registry:
    // no tab op, no close, no group view, no storage.
    for op in ALL_OPS {
        assert!(
            !reg.authorize_tab_op(s_mallory, tab_alice, op),
            "foreign session {op:?} must be denied"
        );
    }
    assert!(!reg.close_tab_authorized(s_mallory, tab_alice));
    assert!(reg.tab_groups_of(s_mallory).is_empty());
    assert!(reg.ungrouped_tabs(s_mallory).is_empty());
    assert!(!reg.assign_tab_to_group(s_mallory, tab_alice, group_alice));
    assert!(reg.create_tab_group(s_mallory, "planted").is_none());
    assert_eq!(storage.storage_get(&reg, s_mallory, ORIGIN, "login"), None);
    assert!(!storage.storage_set(&reg, s_mallory, ORIGIN, "login", "mallory"));
    assert!(!storage.cache_put(&reg, s_mallory, "https://example.test/x", b"mallory"));

    // Foreign agent id is not a home principal either.
    assert!(!reg.is_live_agent(mallory));
    assert_eq!(reg.connect(mallory), None);
    assert_eq!(reg.issue_tab(mallory), None);
    assert_eq!(reg.partition_of(mallory), None);
    assert!(!reg.retire_agent(mallory));

    // Home principals are untouched by every attempt.
    assert!(reg.authorize_tab_op(s_alice, tab_alice, TabOp::Control));
    assert_eq!(reg.tab_groups_of(s_alice).len(), 1);
    assert_eq!(
        storage.storage_get(&reg, s_alice, ORIGIN, "login"),
        Some("alice")
    );
}

/// ISO-14: interleaved same-origin storage + cache writes
/// from two partitions never cross — same keys, same
/// URLs — and remove/clear in one partition leaves the
/// other's entries and accounting intact.
#[test]
fn isolation_corpus_interleaved_storage_cache_zero_leakage() {
    let mut reg = IdentityRegistry::new().expect("registry");
    let (alice, partition_alice) = reg.register_agent().expect("alice");
    let (bob, partition_bob) = reg.register_agent().expect("bob");
    let s_alice = reg.connect(alice).expect("alice session");
    let s_bob = reg.connect(bob).expect("bob session");
    let mut storage = PartitionedStorage::new();

    // Interleave writes to identical keys/URLs.
    for round in 0..3 {
        assert!(storage.storage_set(&reg, s_alice, ORIGIN, "login", &format!("alice-{round}")));
        assert!(storage.storage_set(&reg, s_bob, ORIGIN, "login", &format!("bob-{round}")));
        assert!(storage.cache_put(
            &reg,
            s_alice,
            "https://example.test/page",
            format!("alice-page-{round}").as_bytes()
        ));
        assert!(storage.cache_put(
            &reg,
            s_bob,
            "https://example.test/page",
            format!("bob-page-{round}").as_bytes()
        ));
        assert_eq!(
            storage.storage_get(&reg, s_alice, ORIGIN, "login"),
            Some(format!("alice-{round}").as_str())
        );
        assert_eq!(
            storage.storage_get(&reg, s_bob, ORIGIN, "login"),
            Some(format!("bob-{round}").as_str())
        );
        assert_eq!(
            storage.cache_get(&reg, s_alice, "https://example.test/page"),
            Some(format!("alice-page-{round}").as_bytes())
        );
        assert_eq!(
            storage.cache_get(&reg, s_bob, "https://example.test/page"),
            Some(format!("bob-page-{round}").as_bytes())
        );
    }

    // A second origin in Alice's partition is invisible
    // to Bob even at the same key.
    assert!(storage.storage_set(&reg, s_alice, "https://other.test", "login", "alice-other"));
    assert_eq!(
        storage.storage_get(&reg, s_bob, "https://other.test", "login"),
        None
    );

    // Remove in Alice's partition: Bob's entry and usage
    // accounting are untouched.
    let bob_usage_before = storage.partition_usage(partition_bob);
    assert!(storage.storage_remove(&reg, s_alice, ORIGIN, "login"));
    assert_eq!(storage.storage_get(&reg, s_alice, ORIGIN, "login"), None);
    assert_eq!(
        storage.storage_get(&reg, s_bob, ORIGIN, "login"),
        Some("bob-2")
    );
    assert_eq!(storage.partition_usage(partition_bob), bob_usage_before);

    // Clear Alice's whole partition: storage and cache
    // gone, usage zeroed, Bob fully intact.
    storage.clear_partition(partition_alice);
    assert_eq!(storage.partition_usage(partition_alice), (0, 0));
    assert_eq!(
        storage.storage_get(&reg, s_alice, "https://other.test", "login"),
        None
    );
    assert_eq!(
        storage.cache_get(&reg, s_alice, "https://example.test/page"),
        None
    );
    assert_eq!(
        storage.storage_get(&reg, s_bob, ORIGIN, "login"),
        Some("bob-2")
    );
    assert_eq!(
        storage.cache_get(&reg, s_bob, "https://example.test/page"),
        Some(b"bob-page-2".as_slice())
    );
    assert_eq!(storage.partition_usage(partition_bob), bob_usage_before);
}
