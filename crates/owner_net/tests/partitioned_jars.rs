//! #146: two partitions, same origin, different logins
//! simultaneously; zero cross-partition leakage.

use owner_net::{PartitionKey, PartitionedCookieJars, RequestContext};
use url::Url;

#[test]
fn partitioned_jars_same_origin_different_logins_no_leakage() {
    let mut jars = PartitionedCookieJars::new();
    let alice = PartitionKey::new(1, 1);
    let bob = PartitionKey::new(1, 2);
    // Same numeric value, different issuer = different partition.
    let other_issuer = PartitionKey::new(2, 1);
    let origin = Url::parse("https://example.test/dashboard").unwrap();
    assert!(jars.store_set_cookie(
        alice,
        &origin,
        "session=alice-token; Path=/; Secure; HttpOnly"
    ));
    assert!(jars.store_set_cookie(bob, &origin, "session=bob-token; Path=/; Secure; HttpOnly"));
    let ctx = RequestContext::TopLevelSameSite;
    assert_eq!(
        jars.cookie_header(alice, &origin, ctx).as_deref(),
        Some("session=alice-token")
    );
    assert_eq!(
        jars.cookie_header(bob, &origin, ctx).as_deref(),
        Some("session=bob-token")
    );
    // Unknown partition: nothing, no global fallback.
    assert_eq!(jars.cookie_header(other_issuer, &origin, ctx), None);
    assert!(!jars.has_cookie(other_issuer, "example.test", "session"));
    assert!(jars.has_cookie(alice, "example.test", "session"));
    // Teardown drops only that partition.
    assert!(jars.clear_partition(alice));
    assert_eq!(jars.cookie_header(alice, &origin, ctx), None);
    assert_eq!(
        jars.cookie_header(bob, &origin, ctx).as_deref(),
        Some("session=bob-token")
    );
}
