//! Tier3: owner client vs the #139 two-account HTTPS fixture.
//! Synthetic accounts only; assertions run on the server ledger.

use owner_net::{OwnerFetchClient, RequestContext};
use test_fixture::{
    fixture_ca_pem, SessionPresentation, TwoAccountFixture, ALICE_MARKER, ALICE_PASSWORD,
    ALICE_USER, BOB_MARKER, BOB_PASSWORD, BOB_USER,
};

fn client() -> OwnerFetchClient {
    OwnerFetchClient::new_pinned_root("AiBrowser-Test/0.1", fixture_ca_pem()).unwrap()
}

fn login_body(user: &str, password: &str) -> String {
    format!("user={}&password={}", user.replace('@', "%40"), password)
}

#[tokio::test]
async fn login_dashboard_logout_owner_side() {
    let fixture = TwoAccountFixture::start().unwrap();
    let base = fixture.base_url();
    let mut alice = client();
    // Anonymous dashboard redirects to login, no marker.
    let resp = alice
        .fetch_top_level(
            &format!("{base}/dashboard"),
            None,
            None,
            RequestContext::TopLevelSameSite,
        )
        .await
        .unwrap();
    assert!(!resp.body.contains(ALICE_MARKER));

    // Login: Set-Cookie on the 302 is stored owner-side and the
    // redirected dashboard request carries it.
    let resp = alice
        .fetch_top_level(
            &format!("{base}/login"),
            Some(login_body(ALICE_USER, ALICE_PASSWORD)),
            None,
            RequestContext::TopLevelSameSite,
        )
        .await
        .unwrap();
    assert!(resp.body.contains(ALICE_MARKER));
    assert!(!resp.body.contains(BOB_MARKER));
    assert!(alice.jar().has_cookie("localhost", "session"));
    assert_eq!(
        fixture.ledger_count("/dashboard", Some(ALICE_USER)),
        1,
        "ledger: {:?}",
        fixture.ledger()
    );

    // A second jar (bob) never sees alice's session.
    let mut bob = client();
    let resp = bob
        .fetch_top_level(
            &format!("{base}/login"),
            Some(login_body(BOB_USER, BOB_PASSWORD)),
            None,
            RequestContext::TopLevelSameSite,
        )
        .await
        .unwrap();
    assert!(resp.body.contains(BOB_MARKER));
    assert!(!resp.body.contains(ALICE_MARKER));

    // Logout deletes the cookie owner-side and invalidates
    // server-side; dashboard is anonymous again.
    alice
        .fetch_top_level(
            &format!("{base}/logout"),
            Some(String::new()),
            None,
            RequestContext::TopLevelSameSite,
        )
        .await
        .unwrap();
    assert!(!alice.jar().has_cookie("localhost", "session"));
    let resp = alice
        .fetch_top_level(
            &format!("{base}/dashboard"),
            None,
            None,
            RequestContext::TopLevelSameSite,
        )
        .await
        .unwrap();
    assert!(!resp.body.contains(ALICE_MARKER));
    let ledger = fixture.ledger();
    let last_dash = ledger.iter().rfind(|r| r.path == "/dashboard").unwrap();
    assert_eq!(last_dash.session, SessionPresentation::Absent);
}

#[tokio::test]
async fn cross_origin_redirect_strips_cookie_and_authorization() {
    let origin_a = TwoAccountFixture::start().unwrap();
    let origin_b = TwoAccountFixture::start().unwrap();
    let mut client = client();
    client
        .fetch_top_level(
            &format!("{}/login", origin_a.base_url()),
            Some(login_body(ALICE_USER, ALICE_PASSWORD)),
            None,
            RequestContext::TopLevelSameSite,
        )
        .await
        .unwrap();
    // Redirect A -> B (different port = different origin). The
    // session cookie is host-only for localhost and cookie rules
    // ignore ports, so only the owner's stricter stripping keeps
    // it (and Authorization) off the B hop.
    let target = format!("{}/whoami", origin_b.base_url());
    let encoded = target.replace(':', "%3A").replace('/', "%2F");
    let resp = client
        .fetch_top_level(
            &format!("{}/redirect?to={encoded}", origin_a.base_url()),
            None,
            Some("Bearer synthetic-owner-token"),
            RequestContext::TopLevelSameSite,
        )
        .await
        .unwrap();
    assert_eq!(resp.body, "anonymous");
    // First hop carried both credentials...
    let a_hop = origin_a
        .ledger()
        .into_iter()
        .find(|r| r.path.starts_with("/redirect"))
        .unwrap();
    assert!(a_hop.session_cookie_present);
    assert!(a_hop.authorization_present);
    // ...the cross-origin hop carried neither.
    let b_hop = origin_b
        .ledger()
        .into_iter()
        .find(|r| r.path == "/whoami")
        .unwrap();
    assert!(!b_hop.cookie_present, "cookie leaked cross-origin");
    assert!(!b_hop.authorization_present, "authorization leaked");
    assert_eq!(b_hop.session, SessionPresentation::Absent);
}

#[tokio::test]
async fn subresource_is_credential_free_and_expiry_purges() {
    let fixture = TwoAccountFixture::start_with_ttl(60).unwrap();
    let base = fixture.base_url();
    let mut client = client();
    client
        .fetch_top_level(
            &format!("{base}/login"),
            Some(login_body(ALICE_USER, ALICE_PASSWORD)),
            None,
            RequestContext::TopLevelSameSite,
        )
        .await
        .unwrap();
    let resp = client
        .fetch_subresource(&format!("{base}/whoami"))
        .await
        .unwrap();
    assert_eq!(resp.body, "anonymous");
    let ledger = fixture.ledger();
    let sub = ledger.iter().rfind(|r| r.path == "/whoami").unwrap();
    assert!(!sub.cookie_present);

    // Subresource Set-Cookie never mutates the jar.
    client
        .fetch_subresource(&format!("{base}/set-cookie"))
        .await
        .unwrap();
    assert!(!client.jar().has_cookie("localhost", "planted"));

    // Server-side expiry: after TTL the session no longer resolves
    // even though the jar still presents it (then jar Max-Age
    // purges on its own clock in unit tests).
    fixture.advance_time(61);
    let resp = client
        .fetch_top_level(
            &format!("{base}/dashboard"),
            None,
            None,
            RequestContext::TopLevelSameSite,
        )
        .await
        .unwrap();
    assert!(!resp.body.contains(ALICE_MARKER));
}

#[tokio::test]
async fn cross_origin_hop_cannot_plant_cookie_and_body_redirect_refused() {
    let origin_a = TwoAccountFixture::start().unwrap();
    let origin_b = TwoAccountFixture::start().unwrap();
    let mut client = client();
    // Cross-origin hop Set-Cookie is not stored.
    let target = format!("{}/set-cookie", origin_b.base_url());
    let encoded = target.replace(':', "%3A").replace('/', "%2F");
    client
        .fetch_top_level(
            &format!("{}/redirect?to={encoded}", origin_a.base_url()),
            None,
            None,
            RequestContext::TopLevelSameSite,
        )
        .await
        .unwrap();
    assert!(!client.jar().has_cookie("localhost", "planted"));

    // 307 body-preserving redirect leaving the origin is refused
    // before the body (which can carry credentials) is re-sent.
    let target = format!("{}/whoami", origin_b.base_url());
    let encoded = target.replace(':', "%3A").replace('/', "%2F");
    let result = client
        .fetch_top_level(
            &format!("{}/redirect307?to={encoded}", origin_a.base_url()),
            Some("password=synthetic".into()),
            None,
            RequestContext::TopLevelSameSite,
        )
        .await;
    assert!(result.is_err());
    assert_eq!(origin_b.ledger_count("/whoami", None), 0);
}
