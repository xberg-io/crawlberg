//! Copying a browser's cookie changes into the HTTP store.

use super::*;

/// A store holding `sid=parent; Secure` of `example.com` as a domain cookie.
fn store_with_secure_parent() -> crate::net::cookie::PolicyCookieStore {
    let store = crate::net::cookie::PolicyCookieStore::default();
    set_in(&store, "sid=parent; Secure; Path=/; Domain=example.com");
    store
}

/// `Set-Cookie: raw` from `https://example.com/private`, as another request receives it.
fn set_in(store: &crate::net::cookie::PolicyCookieStore, raw: &str) {
    use reqwest::cookie::CookieStore as _;
    let url = url::Url::parse("https://example.com/private").expect("test URL");
    let header = reqwest::header::HeaderValue::from_str(raw).expect("cookie header");
    store.set_cookies(&mut std::iter::once(&header), &url);
}

#[test]
fn a_cookie_shadowing_a_secure_one_is_copied_back_only_when_a_secure_origin_set_it() {
    for (source_scheme, expected) in [
        (CookieSourceScheme::Secure, vec!["sid=child", "sid=parent"]),
        (CookieSourceScheme::NonSecure, vec!["sid=parent"]),
    ] {
        let mut child = cookie(".example.com", true, -1.0, None);
        child.name = "sid".to_owned();
        child.value = "child".to_owned();
        child.path = "/app".to_owned();
        child.secure = false;
        child.source_scheme = source_scheme;
        let child = browser_cookie(child, 100.0).expect("browser cookie");
        let url = "https://example.com/app";

        let auto = store_with_secure_parent();
        sync_http_store_delta(&auto, &[], &[], std::slice::from_ref(&child), url, url);
        assert_eq!(stored_pairs(&auto), expected, "Auto render");

        let crawled = store_with_secure_parent();
        let crawl = CrawlCookies::default();
        crawl.absorb(&[], &[child]);
        crawl.sync_http_store(&crawled);
        assert_eq!(stored_pairs(&crawled), expected, "crawl");
    }
}

#[test]
fn a_render_does_not_overwrite_or_delete_what_changed_in_the_store_since_its_seed() {
    let url = "https://example.com/private";
    let seed = [on_path("sid", "1", "/private")];
    let changed = [on_path("sid", "2", "/private")];
    for (concurrent, left_by_page, expected) in [
        ("sid=; Path=/private; Max-Age=0", &changed[..], Vec::<&str>::new()),
        ("sid=newer; Path=/private", &changed[..], vec!["sid=newer"]),
        ("sid=newer; Path=/private", &[][..], vec!["sid=newer"]),
    ] {
        let store = crate::net::cookie::PolicyCookieStore::default();
        store_browser_cookie(&store, &seed[0], false);
        set_in(&store, concurrent);

        sync_http_store_delta(&store, &seed, &seed, left_by_page, url, url);

        assert_eq!(stored_pairs(&store), expected, "{concurrent}");
    }
}

#[test]
fn a_crawl_page_does_not_bring_back_a_cookie_another_job_deleted() {
    let store = crate::net::cookie::PolicyCookieStore::default();
    let crawl = CrawlCookies::default();
    crawl.absorb(
        &[],
        &[on_path("sid", "1", "/private"), on_path("other", "1", "/private")],
    );
    crawl.sync_http_store(&store);
    let given = crawl.given();
    set_in(&store, "sid=; Path=/private; Max-Age=0");
    set_in(&store, "other=; Path=/private; Max-Age=0");

    crawl.absorb(
        &given,
        &[on_path("sid", "2", "/private"), on_path("other", "1", "/private")],
    );
    crawl.sync_http_store(&store);

    assert_eq!(stored_pairs(&store), Vec::<String>::new());
}

#[test]
fn the_last_of_two_crawl_pages_that_change_a_cookie_wins_in_the_store() {
    let store = crate::net::cookie::PolicyCookieStore::default();
    let crawl = CrawlCookies::default();
    crawl.absorb(&[], &[on_path("sid", "1", "/private")]);
    crawl.sync_http_store(&store);
    let first = crawl.given();
    let second = crawl.given();

    crawl.absorb(&first, &[on_path("sid", "2", "/private")]);
    crawl.sync_http_store(&store);
    crawl.absorb(&second, &[on_path("sid", "3", "/private")]);
    crawl.sync_http_store(&store);

    assert_eq!(stored_pairs(&store), ["sid=3"]);
}

#[test]
fn a_bypass_response_cookie_reaches_the_store_once() {
    let store = crate::net::cookie::PolicyCookieStore::default();
    let crawl = CrawlCookies::default();
    crawl.absorb_bypass_response("https://example.com/private/a", &set_cookie(&["sid=1; Path=/private"]));

    crawl.sync_http_store(&store);
    assert_eq!(stored_pairs(&store), ["sid=1"]);

    set_in(&store, "sid=; Path=/private; Max-Age=0");
    crawl.sync_http_store(&store);
    assert_eq!(stored_pairs(&store), Vec::<String>::new());
}

#[test]
fn a_bypass_response_cookie_reaches_the_store_after_a_page_has_held_it() {
    let store = crate::net::cookie::PolicyCookieStore::default();
    let crawl = CrawlCookies::default();
    crawl.absorb_bypass_response("https://example.com/private/a", &set_cookie(&["sid=1; Path=/private"]));
    let given = crawl.given();

    // ~keep The browser's copy of the cookie has attributes the response did not set.
    crawl.absorb(&given, &[on_path("sid", "1", "/private")]);
    crawl.sync_http_store(&store);

    assert_eq!(stored_pairs(&store), ["sid=1"]);
}

#[test]
fn a_crawl_page_overwrites_what_an_http_response_of_the_same_crawl_stored() {
    let store = crate::net::cookie::PolicyCookieStore::default();
    let crawl = CrawlCookies::default();
    crawl.absorb(&[], &[on_path("sid", "2", "/private")]);
    crawl.sync_http_store(&store);
    let given = crawl.given();
    set_in(&store, "sid=3; Path=/private");
    crawl.absorb_http_response("https://example.com/private/a", &set_cookie(&["sid=3; Path=/private"]));

    crawl.absorb(&given, &[on_path("sid", "4", "/private")]);
    crawl.sync_http_store(&store);
    assert_eq!(stored_pairs(&store), ["sid=4"]);

    let next = crawl.given();
    crawl.absorb(&next, &[on_path("sid", "5", "/private")]);
    crawl.sync_http_store(&store);
    assert_eq!(stored_pairs(&store), ["sid=5"]);
}

#[test]
fn a_page_deletion_of_a_bypass_cookie_not_yet_copied_is_applied_as_a_page_deletion() {
    let store = crate::net::cookie::PolicyCookieStore::default();
    set_in(&store, "sid=1; Secure; Path=/private");
    let crawl = CrawlCookies::default();
    crawl.absorb_bypass_response("http://example.com/private/a", &set_cookie(&["sid=1; Path=/private"]));
    let given = crawl.given();

    crawl.absorb(&given, &[]);
    crawl.sync_http_store(&store);

    // ~keep A response's deletion from the insecure origin could not remove the `Secure` cookie.
    assert_eq!(stored_pairs(&store), Vec::<String>::new());
}
