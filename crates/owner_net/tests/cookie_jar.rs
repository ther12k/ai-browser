use owner_net::{CookieJar, RequestContext};
use url::Url;

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}
const NOW: u64 = 1_700_000_000;
const SAME: RequestContext = RequestContext::TopLevelSameSite;

#[test]
fn host_only_cookie_not_sent_to_subdomain() {
    let mut jar = CookieJar::new();
    assert!(jar.store_set_cookie_at(&url("https://example.test/"), "a=1; Path=/", NOW));
    assert!(jar
        .cookie_header_at(&url("https://example.test/"), SAME, NOW)
        .is_some());
    assert!(jar
        .cookie_header_at(&url("https://sub.example.test/"), SAME, NOW)
        .is_none());
}

#[test]
fn domain_cookie_matches_subdomain_but_not_foreign() {
    let mut jar = CookieJar::new();
    assert!(jar.store_set_cookie_at(
        &url("https://sub.example.test/"),
        "a=1; Domain=example.test; Path=/",
        NOW
    ));
    assert!(jar
        .cookie_header_at(&url("https://other.example.test/"), SAME, NOW)
        .is_some());
    assert!(jar
        .cookie_header_at(&url("https://example.test.evil.test/"), SAME, NOW)
        .is_none());
    // A host cannot set cookies for an unrelated domain.
    assert!(!jar.store_set_cookie_at(
        &url("https://example.test/"),
        "b=2; Domain=evil.test; Path=/",
        NOW
    ));
    assert!(!jar.has_cookie("evil.test", "b"));
}

#[test]
fn path_matching_and_default_path() {
    let mut jar = CookieJar::new();
    assert!(jar.store_set_cookie_at(&url("https://example.test/app/login"), "a=1", NOW));
    assert!(jar
        .cookie_header_at(&url("https://example.test/app/home"), SAME, NOW)
        .is_some());
    assert!(jar
        .cookie_header_at(&url("https://example.test/application"), SAME, NOW)
        .is_none());
    assert!(jar
        .cookie_header_at(&url("https://example.test/other"), SAME, NOW)
        .is_none());
}

#[test]
fn secure_cookie_https_only_and_not_set_over_http() {
    let mut jar = CookieJar::new();
    assert!(!jar.store_set_cookie_at(&url("http://example.test/"), "a=1; Secure; Path=/", NOW));
    assert!(jar.store_set_cookie_at(&url("https://example.test/"), "a=1; Secure; Path=/", NOW));
    assert!(jar
        .cookie_header_at(&url("http://example.test/"), SAME, NOW)
        .is_none());
    assert!(jar
        .cookie_header_at(&url("https://example.test/"), SAME, NOW)
        .is_some());
}

#[test]
fn expiry_max_age_expires_and_logout_deletion() {
    let mut jar = CookieJar::new();
    assert!(jar.store_set_cookie_at(
        &url("https://example.test/"),
        "a=1; Path=/; Max-Age=60",
        NOW
    ));
    assert!(jar
        .cookie_header_at(&url("https://example.test/"), SAME, NOW + 59)
        .is_some());
    assert!(jar
        .cookie_header_at(&url("https://example.test/"), SAME, NOW + 60)
        .is_none());
    // Expires in the past deletes; Max-Age wins over Expires.
    assert!(jar.store_set_cookie_at(
        &url("https://example.test/"),
        "b=2; Path=/; Expires=Wed, 21 Oct 2015 07:28:00 GMT; Max-Age=3600",
        NOW
    ));
    assert!(jar.has_cookie("example.test", "b"));
    assert!(jar.store_set_cookie_at(&url("https://example.test/"), "b=; Path=/; Max-Age=0", NOW));
    assert!(!jar.has_cookie("example.test", "b"));
}

#[test]
fn samesite_matrix() {
    let mut jar = CookieJar::new();
    for (name, attr) in [
        ("strict", "SameSite=Strict"),
        ("lax", "SameSite=Lax"),
        ("none", "SameSite=None; Secure"),
    ] {
        assert!(jar.store_set_cookie_at(
            &url("https://example.test/"),
            &format!("{name}=1; Path=/; {attr}"),
            NOW
        ));
    }
    let cross_get = jar
        .cookie_header_at(
            &url("https://example.test/"),
            RequestContext::TopLevelCrossSite { safe_method: true },
            NOW,
        )
        .unwrap();
    assert!(cross_get.contains("lax=1") && cross_get.contains("none=1"));
    assert!(!cross_get.contains("strict=1"));
    let cross_post = jar
        .cookie_header_at(
            &url("https://example.test/"),
            RequestContext::TopLevelCrossSite { safe_method: false },
            NOW,
        )
        .unwrap();
    assert_eq!(cross_post, "none=1");
    let sub_cross = jar
        .cookie_header_at(
            &url("https://example.test/"),
            RequestContext::Subresource { same_site: false },
            NOW,
        )
        .unwrap();
    assert_eq!(sub_cross, "none=1");
    // SameSite=None without Secure is refused.
    assert!(!jar.store_set_cookie_at(
        &url("https://example.test/"),
        "bad=1; Path=/; SameSite=None",
        NOW
    ));
}

#[test]
fn prefix_hardening_and_httponly_presence_only() {
    let mut jar = CookieJar::new();
    assert!(!jar.store_set_cookie_at(
        &url("https://example.test/"),
        "__Host-a=1; Path=/app; Secure",
        NOW
    ));
    assert!(!jar.store_set_cookie_at(
        &url("https://example.test/"),
        "__Host-a=1; Path=/; Secure; Domain=example.test",
        NOW
    ));
    assert!(jar.store_set_cookie_at(
        &url("https://example.test/"),
        "__Host-a=secret; Path=/; Secure; HttpOnly",
        NOW
    ));
    assert!(jar.has_cookie("example.test", "__Host-a"));
    // Debug never leaks values.
    assert!(!format!("{jar:?}").contains("secret"));
}

#[test]
fn replacement_and_ordering_longer_path_first() {
    let mut jar = CookieJar::new();
    assert!(jar.store_set_cookie_at(&url("https://example.test/"), "a=root; Path=/", NOW));
    assert!(jar.store_set_cookie_at(&url("https://example.test/app/"), "a=app; Path=/app", NOW));
    let header = jar
        .cookie_header_at(&url("https://example.test/app/x"), SAME, NOW)
        .unwrap();
    assert_eq!(header, "a=app; a=root");
    assert!(jar.store_set_cookie_at(&url("https://example.test/"), "a=new; Path=/", NOW));
    let header = jar
        .cookie_header_at(&url("https://example.test/"), SAME, NOW)
        .unwrap();
    assert_eq!(header, "a=new");
}

#[test]
fn expires_out_of_range_ignored_without_wrap() {
    let mut jar = CookieJar::new();
    // Absurd years / invalid days: attribute ignored, cookie is a
    // session cookie, no panic or wrapped expiry.
    for header in [
        "a=1; Path=/; Expires=Wed, 21 Oct 99999999999 07:28:00 GMT",
        "a=1; Path=/; Expires=Wed, 31 Feb 2030 07:28:00 GMT",
        "a=1; Path=/; Expires=Wed, 21 Oct -5 07:28:00 GMT",
    ] {
        assert!(jar.store_set_cookie_at(&url("https://example.test/"), header, NOW));
        assert!(jar.has_cookie("example.test", "a"));
    }
}

#[test]
fn clear_host_drops_parent_domain_cookies_too() {
    let mut jar = CookieJar::new();
    assert!(jar.store_set_cookie_at(
        &url("https://sub.example.test/"),
        "a=1; Domain=example.test; Path=/",
        NOW
    ));
    assert!(jar.store_set_cookie_at(&url("https://other.test/"), "b=2; Path=/", NOW));
    jar.clear_host("sub.example.test");
    assert!(!jar.has_cookie("example.test", "a"));
    assert!(jar.has_cookie("other.test", "b"));
}

#[test]
fn pre_epoch_expires_deletes_existing_cookie() {
    let mut jar = CookieJar::new();
    assert!(jar.store_set_cookie_at(&url("https://example.test/"), "a=1; Path=/", NOW));
    assert!(jar.store_set_cookie_at(
        &url("https://example.test/"),
        "a=; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
        NOW
    ));
    assert!(!jar.has_cookie("example.test", "a"));
    assert!(jar.store_set_cookie_at(&url("https://example.test/"), "a=1; Path=/", NOW));
    assert!(jar.store_set_cookie_at(
        &url("https://example.test/"),
        "a=; Path=/; Expires=Mon, 01 Jan 1601 00:00:00 GMT",
        NOW
    ));
    assert!(!jar.has_cookie("example.test", "a"));
}
