use test_fixture::*;

fn client() -> reqwest::Client {
    let cert = reqwest::Certificate::from_pem(fixture_ca_pem().as_bytes()).expect("cert");
    reqwest::Client::builder()
        .tls_built_in_root_certs(false)
        .no_proxy()
        .add_root_certificate(cert)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client")
}

async fn login(
    client: &reqwest::Client,
    base: &str,
    user: &str,
    password: &str,
) -> reqwest::Response {
    client
        .post(format!("{base}/login"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!(
            "user={}&password={}",
            user.replace('@', "%40"),
            password
        ))
        .send()
        .await
        .expect("login request")
}

fn session_cookie(response: &reqwest::Response) -> String {
    let header = response
        .headers()
        .get("set-cookie")
        .expect("set-cookie")
        .to_str()
        .expect("header text")
        .to_string();
    assert!(header.contains("HttpOnly"), "{header}");
    assert!(header.contains("Secure"), "{header}");
    assert!(header.contains("SameSite=Lax"), "{header}");
    header.split(';').next().expect("cookie pair").to_string()
}

#[tokio::test]
async fn login_redirect_dashboard_shows_only_own_marker() {
    let fixture = TwoAccountFixture::start().expect("fixture");
    let base = fixture.base_url();
    let client = client();

    let response = login(&client, &base, ALICE_USER, ALICE_PASSWORD).await;
    assert_eq!(response.status(), 302);
    assert_eq!(response.headers()["location"], "/dashboard");
    let alice_cookie = session_cookie(&response);
    assert_eq!(
        alice_cookie, "session=sess-0001",
        "deterministic first session"
    );

    let dashboard = client
        .get(format!("{base}/dashboard"))
        .header("cookie", &alice_cookie)
        .send()
        .await
        .expect("dashboard");
    assert_eq!(dashboard.status(), 200);
    let body = dashboard.text().await.expect("body");
    assert!(body.contains(ALICE_MARKER), "{body}");
    assert!(!body.contains(BOB_MARKER), "{body}");

    // Second account gets its own session and only its own marker.
    let response = login(&client, &base, BOB_USER, BOB_PASSWORD).await;
    let bob_cookie = session_cookie(&response);
    assert_eq!(bob_cookie, "session=sess-0002");
    let body = client
        .get(format!("{base}/dashboard"))
        .header("cookie", &bob_cookie)
        .send()
        .await
        .expect("bob dashboard")
        .text()
        .await
        .expect("body");
    assert!(body.contains(BOB_MARKER), "{body}");
    assert!(!body.contains(ALICE_MARKER), "{body}");

    // Server-side ledger: exactly the requests made, correctly attributed.
    assert_eq!(fixture.ledger_count("/dashboard", Some(ALICE_USER)), 1);
    assert_eq!(fixture.ledger_count("/dashboard", Some(BOB_USER)), 1);
    assert_eq!(fixture.ledger_count("/dashboard", None), 0);
}

#[tokio::test]
async fn anonymous_dashboard_redirects_to_login() {
    let fixture = TwoAccountFixture::start().expect("fixture");
    let response = client()
        .get(format!("{}/dashboard", fixture.base_url()))
        .send()
        .await
        .expect("dashboard");
    assert_eq!(response.status(), 302);
    assert_eq!(response.headers()["location"], "/login");
    assert_eq!(fixture.ledger_count("/dashboard", None), 1);
}

#[tokio::test]
async fn wrong_password_gets_no_session_cookie() {
    let fixture = TwoAccountFixture::start().expect("fixture");
    let response = login(&client(), &fixture.base_url(), ALICE_USER, "wrong").await;
    assert_eq!(response.status(), 401);
    assert!(response.headers().get("set-cookie").is_none());
}

#[tokio::test]
async fn logout_invalidates_session_server_side() {
    let fixture = TwoAccountFixture::start().expect("fixture");
    let base = fixture.base_url();
    let client = client();
    let cookie = session_cookie(&login(&client, &base, ALICE_USER, ALICE_PASSWORD).await);

    let response = client
        .post(format!("{base}/logout"))
        .header("cookie", &cookie)
        .send()
        .await
        .expect("logout");
    assert_eq!(response.status(), 302);
    assert!(response.headers()["set-cookie"]
        .to_str()
        .expect("header")
        .contains("Max-Age=0"));

    // Replaying the old cookie no longer resolves.
    let whoami = client
        .get(format!("{base}/whoami"))
        .header("cookie", &cookie)
        .send()
        .await
        .expect("whoami")
        .text()
        .await
        .expect("body");
    assert_eq!(whoami, "anonymous");
}

#[tokio::test]
async fn session_expires_on_logical_clock() {
    let fixture = TwoAccountFixture::start_with_ttl(60).expect("fixture");
    let base = fixture.base_url();
    let client = client();
    let cookie = session_cookie(&login(&client, &base, BOB_USER, BOB_PASSWORD).await);

    fixture.advance_time(59);
    let whoami = client
        .get(format!("{base}/whoami"))
        .header("cookie", &cookie)
        .send()
        .await
        .expect("whoami")
        .text()
        .await
        .expect("body");
    assert_eq!(whoami, BOB_USER);

    fixture.advance_time(1); // exactly at TTL: expired
    let whoami = client
        .get(format!("{base}/whoami"))
        .header("cookie", &cookie)
        .send()
        .await
        .expect("whoami at ttl")
        .text()
        .await
        .expect("body");
    assert_eq!(whoami, "anonymous");

    fixture.advance_time(1);
    let whoami = client
        .get(format!("{base}/whoami"))
        .header("cookie", &cookie)
        .send()
        .await
        .expect("whoami")
        .text()
        .await
        .expect("body");
    assert_eq!(whoami, "anonymous");
}

#[tokio::test]
async fn plain_http_to_fixture_port_fails() {
    let fixture = TwoAccountFixture::start().expect("fixture");
    let result = client()
        .get(format!("http://127.0.0.1:{}/", fixture.addr().port()))
        .send()
        .await;
    assert!(result.is_err(), "fixture must not serve plain HTTP");
}

#[tokio::test]
async fn ledger_classifies_session_presentation_without_token_values() {
    let fixture = TwoAccountFixture::start().expect("fixture");
    let base = fixture.base_url();
    let client = client();

    // Absent: no cookie header at all.
    client
        .get(format!("{base}/whoami"))
        .send()
        .await
        .expect("absent");
    // Absent: unrelated cookie only.
    client
        .get(format!("{base}/whoami"))
        .header("cookie", "theme=dark")
        .send()
        .await
        .expect("unrelated");
    // Unresolved: session cookie sent, unknown id.
    client
        .get(format!("{base}/whoami"))
        .header("cookie", "session=sess-9999")
        .send()
        .await
        .expect("unresolved");
    // Valid.
    let cookie = session_cookie(&login(&client, &base, ALICE_USER, ALICE_PASSWORD).await);
    client
        .get(format!("{base}/whoami"))
        .header("cookie", &cookie)
        .send()
        .await
        .expect("valid");

    let whoami: Vec<_> = fixture
        .ledger()
        .into_iter()
        .filter(|r| r.path == "/whoami")
        .collect();
    assert_eq!(whoami.len(), 4);
    assert_eq!(whoami[0].session, SessionPresentation::Absent);
    assert!(!whoami[0].cookie_present && !whoami[0].session_cookie_present);
    assert_eq!(whoami[1].session, SessionPresentation::Absent);
    assert!(whoami[1].cookie_present && !whoami[1].session_cookie_present);
    assert_eq!(whoami[2].session, SessionPresentation::Unresolved);
    assert!(whoami[2].session_cookie_present && whoami[2].account.is_none());
    assert_eq!(whoami[3].session, SessionPresentation::Valid);
    assert_eq!(whoami[3].account.as_deref(), Some(ALICE_USER));
}
