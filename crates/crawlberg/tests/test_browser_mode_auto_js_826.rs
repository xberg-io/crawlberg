//! Regression tests for xberg-io/crawlberg#826: `BrowserMode::Auto` must re-fetch with the
//! browser and re-run extraction when the HTTP response sets `js_render_hint`.
//!
//! Tests that launch Chrome skip (rather than fail) when Chrome is unavailable.

#![cfg(feature = "browser")]

use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

use crawlberg::{
    BrowserBackend, BrowserConfig, BrowserMode, CrawlConfig, CrawlError, DispatchProfile, EscalationStrategy,
    FixedBudget, create_engine, scrape,
};
#[cfg(feature = "browser-native")]
use crawlberg::{CrawlEngine, HostMatcher};
use tracing::instrument::WithSubscriber;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

mod common;
use common::{announce_chrome_skip, expect_chrome_or_skip, is_missing_chrome_message};

const ISSUE_SPA_HTML: &str =
    r#"<div id="root"></div><script>document.getElementById("root").innerHTML = "<p>rendered</p>"</script>"#;

fn config_with_mode(mode: BrowserMode) -> CrawlConfig {
    CrawlConfig {
        browser: BrowserConfig {
            backend: BrowserBackend::Chromiumoxide,
            mode,
            timeout: Duration::from_secs(20),
            ..BrowserConfig::default()
        },
        respect_robots_txt: false,
        retry_count: 0,
        ..CrawlConfig::builder().allow_private_networks(true).build()
    }
}

fn chrome_available(test_name: &str) -> bool {
    expect_chrome_or_skip(test_name, chromiumoxide::browser::BrowserConfig::builder().build()).is_some()
}

fn chrome_missing(test_name: &str, error: &CrawlError) -> bool {
    let message = error.to_string();
    if is_missing_chrome_message(&message) {
        announce_chrome_skip(test_name, &message);
        return true;
    }
    false
}

async fn count_requests_at(site: &MockServer, target_path: &str) -> usize {
    site.received_requests()
        .await
        .expect("wiremock must record requests")
        .iter()
        .filter(|req| req.url.path() == target_path)
        .count()
}

fn unused_local_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().expect("read local addr").port();
    drop(listener);
    port
}

/// (a) The issue #826 SPA shell in `BrowserMode::Auto` fetches over HTTP once, sees
/// `js_render_hint == true`, re-renders with Chrome, and returns the rendered text with
/// `browser_used == true`.
#[tokio::test]
async fn auto_mode_renders_spa_shell_and_returns_rendered_text() {
    let test_name = "auto_mode_renders_spa_shell_and_returns_rendered_text";
    if !chrome_available(test_name) {
        return;
    }

    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ISSUE_SPA_HTML, "text/html"))
        .mount(&site)
        .await;

    let engine = create_engine(Some(config_with_mode(BrowserMode::Auto))).expect("engine builds");
    let result = match scrape(&engine, &format!("{}/", site.uri())).await {
        Ok(result) => result,
        Err(error) if chrome_missing(test_name, &error) => return,
        Err(error) => panic!("{test_name}: {error:?}"),
    };

    assert!(result.browser_used, "{test_name}: expected browser_used == true");
    assert!(
        result.html.contains(r#"<div id="root"><p>rendered</p></div>"#),
        "{test_name}: expected rendered DOM, got: {}",
        result.html
    );
    let markdown = result.markdown.as_ref().expect("markdown must be present");
    assert!(
        markdown.content.contains("rendered"),
        "{test_name}: expected rendered markdown, got: {}",
        markdown.content
    );
    assert_eq!(
        count_requests_at(&site, "/").await,
        2,
        "{test_name}: page must be fetched once over HTTP and once by Chrome"
    );
}

/// Auto mode must render at most once even if the browser-rendered DOM still triggers
/// `js_render_hint`.
#[tokio::test]
async fn auto_mode_does_not_loop_when_rendered_page_still_hints_js() {
    let test_name = "auto_mode_does_not_loop_when_rendered_page_still_hints_js";
    if !chrome_available(test_name) {
        return;
    }

    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(r#"<html><body><div id="root"></div></body></html>"#, "text/html"),
        )
        .mount(&site)
        .await;

    let engine = create_engine(Some(config_with_mode(BrowserMode::Auto))).expect("engine builds");
    let result = match scrape(&engine, &format!("{}/", site.uri())).await {
        Ok(result) => result,
        Err(error) if chrome_missing(test_name, &error) => return,
        Err(error) => panic!("{test_name}: {error:?}"),
    };

    assert!(result.browser_used, "{test_name}: expected browser_used == true");
    assert!(
        result.js_render_hint,
        "{test_name}: empty mount still hints JS after render"
    );
    assert_eq!(
        count_requests_at(&site, "/").await,
        2,
        "{test_name}: must perform exactly one HTTP fetch and one browser render"
    );
}

/// Auto mode re-fetches the landed `final_url` after an HTTP redirect, not the initial URL.
#[tokio::test]
async fn auto_mode_renders_landed_final_url_after_redirect() {
    let test_name = "auto_mode_renders_landed_final_url_after_redirect";
    if !chrome_available(test_name) {
        return;
    }

    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/old"))
        .respond_with(ResponseTemplate::new(301).append_header("location", "/app"))
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ISSUE_SPA_HTML, "text/html"))
        .mount(&site)
        .await;

    let engine = create_engine(Some(config_with_mode(BrowserMode::Auto))).expect("engine builds");
    let result = match scrape(&engine, &format!("{}/old", site.uri())).await {
        Ok(result) => result,
        Err(error) if chrome_missing(test_name, &error) => return,
        Err(error) => panic!("{test_name}: {error:?}"),
    };

    assert!(result.browser_used);
    assert_eq!(result.final_url, format!("{}/app", site.uri()));
    assert!(result.html.contains(r#"<div id="root"><p>rendered</p></div>"#));
    assert!(result.markdown.as_ref().is_some_and(|m| m.content.contains("rendered")));
    assert_eq!(
        count_requests_at(&site, "/old").await,
        1,
        "redirect source is requested once over HTTP"
    );
    assert_eq!(
        count_requests_at(&site, "/app").await,
        2,
        "landed SPA page is requested once over HTTP and once by Chrome"
    );
}

/// (b) `BrowserMode::Auto` on a normal server-rendered page with substantial text does NOT use
/// the browser and requests the page only once.
#[tokio::test]
async fn auto_mode_does_not_use_browser_for_server_rendered_page() {
    let site = MockServer::start().await;
    let prose = "This server-rendered article already contains substantial readable content. ".repeat(10);
    let html = format!(
        "<!doctype html><html><head><title>Article</title></head>\
         <body><main><h1>Article</h1><p>{prose}</p></main>\
         <script src=\"/analytics.js\"></script></body></html>"
    );
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(html, "text/html"))
        .mount(&site)
        .await;

    let engine = create_engine(Some(config_with_mode(BrowserMode::Auto))).expect("engine builds");
    let result = scrape(&engine, &format!("{}/", site.uri()))
        .await
        .expect("scrape succeeds");

    assert!(!result.js_render_hint);
    assert!(!result.browser_used);
    assert_eq!(count_requests_at(&site, "/").await, 1);
}

/// (c) `BrowserMode::Never` on the SPA shell must never use the browser.
#[tokio::test]
async fn never_mode_does_not_render_spa_shell() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ISSUE_SPA_HTML, "text/html"))
        .mount(&site)
        .await;

    let engine = create_engine(Some(config_with_mode(BrowserMode::Never))).expect("engine builds");
    let result = scrape(&engine, &format!("{}/", site.uri()))
        .await
        .expect("scrape succeeds");

    assert!(result.js_render_hint);
    assert!(!result.browser_used);
    assert!(result.html.contains(r#"<div id="root"></div>"#));
    assert!(
        !result.html.contains(r#"<div id="root"><p>rendered</p></div>"#),
        "raw HTTP HTML must keep the empty SPA mount"
    );
    assert!(
        !result.markdown.as_ref().is_some_and(|m| m.content.contains("rendered")),
        "unrendered SPA shell must not produce rendered markdown"
    );
    assert_eq!(count_requests_at(&site, "/").await, 1);
}

/// (d) `BrowserMode::Always` still renders the SPA shell directly without an HTTP pre-fetch.
#[tokio::test]
async fn always_mode_still_renders_spa_shell() {
    let test_name = "always_mode_still_renders_spa_shell";
    if !chrome_available(test_name) {
        return;
    }

    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ISSUE_SPA_HTML, "text/html"))
        .mount(&site)
        .await;

    let engine = create_engine(Some(config_with_mode(BrowserMode::Always))).expect("engine builds");
    let result = match scrape(&engine, &format!("{}/", site.uri())).await {
        Ok(result) => result,
        Err(error) if chrome_missing(test_name, &error) => return,
        Err(error) => panic!("{test_name}: {error:?}"),
    };

    assert!(result.browser_used);
    assert!(result.html.contains(r#"<div id="root"><p>rendered</p></div>"#));
    assert!(result.markdown.as_ref().is_some_and(|m| m.content.contains("rendered")));
    assert_eq!(
        count_requests_at(&site, "/").await,
        1,
        "{test_name}: BrowserMode::Always goes straight to Chrome once"
    );
}

/// (e1) Non-HTML responses (`application/json`, `text/plain`) containing SPA-looking markup must
/// not trigger a browser render.
#[tokio::test]
async fn auto_mode_does_not_render_non_html_responses_with_spa_markup() {
    let site = MockServer::start().await;
    let json_wrapped = format!(r#"{{"html":{}}}"#, serde_json::to_string(ISSUE_SPA_HTML).unwrap());
    Mock::given(method("GET"))
        .and(path("/json"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(json_wrapped, "application/json"))
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/json-raw"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ISSUE_SPA_HTML, "application/json"))
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/plain"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ISSUE_SPA_HTML, "text/plain"))
        .mount(&site)
        .await;

    let engine = create_engine(Some(config_with_mode(BrowserMode::Auto))).expect("engine builds");
    for route in ["/json", "/json-raw", "/plain"] {
        let result = scrape(&engine, &format!("{}{route}", site.uri()))
            .await
            .unwrap_or_else(|e| panic!("scrape of {route} must succeed: {e:?}"));
        if route == "/json" {
            assert!(
                !result.js_render_hint,
                "{route}: JSON object must not set js_render_hint"
            );
        }
        assert!(!result.browser_used, "{route}: non-HTML must not launch browser");
        assert_eq!(
            count_requests_at(&site, route).await,
            1,
            "{route}: non-HTML must be requested once"
        );
    }
}

/// (e2) Malformed/truncated HTML and empty bodies must not panic or unexpectedly launch a browser.
#[tokio::test]
async fn auto_mode_handles_malformed_truncated_and_empty_html_safely() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/empty"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("", "text/html"))
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/truncated"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "<html><body><h1>Broken<p>Unclosed paragraph <<< <!-- unterminated",
            "text/html",
        ))
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/truncated-spa"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<!doctype html><html><body><div id="root"><script>unclosed((("#,
            "text/html",
        ))
        .mount(&site)
        .await;

    let engine = create_engine(Some(config_with_mode(BrowserMode::Auto))).expect("engine builds");

    let empty = scrape(&engine, &format!("{}/empty", site.uri()))
        .await
        .expect("empty body must not fail");
    assert!(!empty.js_render_hint);
    assert!(!empty.browser_used);
    assert_eq!(count_requests_at(&site, "/empty").await, 1);

    let truncated = scrape(&engine, &format!("{}/truncated", site.uri()))
        .await
        .expect("truncated non-SPA HTML must not fail");
    assert!(!truncated.js_render_hint);
    assert!(!truncated.browser_used);
    assert_eq!(count_requests_at(&site, "/truncated").await, 1);

    // ~keep Point endpoint at a closed port so this check exercises malformed SPA HTML handling
    // ~keep cleanly without depending on Chrome installation.
    let mut closed_endpoint_config = config_with_mode(BrowserMode::Auto);
    closed_endpoint_config.browser.endpoint =
        Some(format!("ws://127.0.0.1:{}/devtools/browser/test", unused_local_port()));
    let fallback_engine = create_engine(Some(closed_endpoint_config)).expect("engine builds");
    let truncated_spa = scrape(&fallback_engine, &format!("{}/truncated-spa", site.uri()))
        .await
        .expect("truncated SPA HTML must not panic or fail");
    assert!(!truncated_spa.browser_used);
    assert_eq!(count_requests_at(&site, "/truncated-spa").await, 1);
}

/// (e3) A page whose script text merely mentions `<div id="root"></div>` follows existing
/// raw-text masking semantics and does not trigger a browser render.
#[tokio::test]
async fn auto_mode_ignores_spa_mount_mentioned_inside_script_text() {
    let site = MockServer::start().await;
    let html = r#"<html><body>
        <p>This server-rendered article has real prose in it, enough words that the
        sparse-content rule cannot decide the page on its own.</p>
        <script>var shell = '<div id="root"></div>';</script>
    </body></html>"#;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(html, "text/html"))
        .mount(&site)
        .await;

    let engine = create_engine(Some(config_with_mode(BrowserMode::Auto))).expect("engine builds");
    let result = scrape(&engine, &format!("{}/", site.uri()))
        .await
        .expect("scrape succeeds");

    assert!(!result.js_render_hint);
    assert!(!result.browser_used);
    assert_eq!(count_requests_at(&site, "/").await, 1);
}

/// (e4) When the browser re-fetch fails (e.g. `browser.endpoint` points at a closed port),
/// `BrowserMode::Auto` returns the original HTTP result rather than failing the scrape.
#[tokio::test]
async fn auto_mode_returns_http_result_when_browser_refetch_fails() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ISSUE_SPA_HTML, "text/html"))
        .mount(&site)
        .await;

    let mut config = config_with_mode(BrowserMode::Auto);
    config.browser.endpoint = Some(format!("ws://127.0.0.1:{}/devtools/browser/test", unused_local_port()));
    let engine = create_engine(Some(config)).expect("engine builds");

    let result = scrape(&engine, &format!("{}/", site.uri()))
        .await
        .expect("failed browser fallback must return original HTTP result");

    assert!(result.js_render_hint);
    assert!(!result.browser_used);
    assert!(result.html.contains(r#"id="root""#));
    assert_eq!(count_requests_at(&site, "/").await, 1);
}

/// (e5) `EscalationStrategy::None` (and `BypassOnly`) must prevent `BrowserMode::Auto` from
/// using the browser.
#[tokio::test]
async fn auto_mode_respects_non_browser_escalation_strategies() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ISSUE_SPA_HTML, "text/html"))
        .mount(&site)
        .await;

    for strategy in [EscalationStrategy::None, EscalationStrategy::BypassOnly] {
        let mut config = config_with_mode(BrowserMode::Auto);
        config.dispatch = Some(DispatchProfile::builder().strategy(strategy).build());
        let engine = create_engine(Some(config)).expect("engine builds");

        let result = scrape(&engine, &format!("{}/", site.uri()))
            .await
            .expect("scrape succeeds");
        assert!(result.js_render_hint, "{strategy:?}: hint still computed");
        assert!(!result.browser_used, "{strategy:?}: must not launch browser");
    }

    assert_eq!(
        count_requests_at(&site, "/").await,
        2,
        "each strategy must perform exactly one HTTP request and zero browser requests"
    );
}

/// (e6) `BrowserMode::Auto` respects the configured `EscalationBudget`: an exhausted budget
/// skips the browser fallback, and a funded budget is debited on render.
#[tokio::test]
async fn auto_mode_respects_escalation_budget() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ISSUE_SPA_HTML, "text/html"))
        .mount(&site)
        .await;

    let zero_budget = Arc::new(FixedBudget::new(0));
    let mut config = config_with_mode(BrowserMode::Auto);
    config.dispatch = Some(DispatchProfile::builder().escalation_budget(zero_budget).build());
    let engine = create_engine(Some(config)).expect("engine builds");

    let result = scrape(&engine, &format!("{}/", site.uri()))
        .await
        .expect("scrape succeeds");
    assert!(result.js_render_hint);
    assert!(!result.browser_used, "zero budget must prevent browser fallback");
    assert_eq!(count_requests_at(&site, "/").await, 1);

    let test_name = "auto_mode_respects_escalation_budget";
    if !chrome_available(test_name) {
        return;
    }

    let one_cent_budget = Arc::new(FixedBudget::new(1));
    let mut funded_config = config_with_mode(BrowserMode::Auto);
    funded_config.dispatch = Some(
        DispatchProfile::builder()
            .escalation_budget(Arc::clone(&one_cent_budget) as crawlberg::DynEscalationBudget)
            .build(),
    );
    let funded_engine = create_engine(Some(funded_config)).expect("engine builds");

    let first = match scrape(&funded_engine, &format!("{}/", site.uri())).await {
        Ok(result) => result,
        Err(error) if chrome_missing(test_name, &error) => return,
        Err(error) => panic!("{test_name}: {error:?}"),
    };
    assert!(first.browser_used, "first scrape consumes the 1-cent budget");
    assert!(first.html.contains(r#"<div id="root"><p>rendered</p></div>"#));
    assert_eq!(one_cent_budget.remaining(), 0);

    let second = scrape(&funded_engine, &format!("{}/", site.uri()))
        .await
        .expect("second scrape succeeds without browser");
    assert!(
        !second.browser_used,
        "second scrape must not launch browser once budget is exhausted"
    );
}

/// (e7) HTTP error statuses returned via `soft_http_errors` must not trigger a browser launch
/// even when their body looks like an SPA shell.
#[tokio::test]
async fn auto_mode_does_not_render_soft_http_error_pages() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/missing"))
        .respond_with(ResponseTemplate::new(404).set_body_raw(ISSUE_SPA_HTML, "text/html"))
        .mount(&site)
        .await;

    let mut config = config_with_mode(BrowserMode::Auto);
    config.soft_http_errors = true;
    let engine = create_engine(Some(config)).expect("engine builds");

    let result = scrape(&engine, &format!("{}/missing", site.uri()))
        .await
        .expect("soft 404 returns Ok");

    assert_eq!(result.status_code, 404);
    assert!(!result.browser_used, "404 error page must not launch browser");
    assert_eq!(count_requests_at(&site, "/missing").await, 1);
}

/// An error status that only the browser gets must not replace the successful HTTP result.
#[tokio::test]
async fn auto_mode_keeps_http_result_when_browser_render_gets_an_error_status() {
    let test_name = "auto_mode_keeps_http_result_when_browser_render_gets_an_error_status";
    if !chrome_available(test_name) {
        return;
    }

    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ISSUE_SPA_HTML, "text/html"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(500).set_body_raw("<p>refused</p>", "text/html"))
        .with_priority(2)
        .mount(&site)
        .await;

    let mut config = config_with_mode(BrowserMode::Auto);
    config.soft_http_errors = true;
    let engine = create_engine(Some(config)).expect("engine builds");

    let result = scrape(&engine, &format!("{}/", site.uri()))
        .await
        .expect("the HTTP result is returned");

    assert_eq!(result.status_code, 200, "{test_name}");
    assert!(!result.browser_used, "{test_name}: the HTTP result must be kept");
    assert!(!result.html.contains("refused"), "{test_name}: got {}", result.html);
    assert_eq!(
        count_requests_at(&site, "/").await,
        2,
        "{test_name}: Chrome must have asked"
    );
}

#[cfg(feature = "browser-native")]
fn native_auto_config() -> CrawlConfig {
    CrawlConfig {
        browser: BrowserConfig {
            backend: BrowserBackend::Native,
            mode: BrowserMode::Auto,
            timeout: Duration::from_secs(20),
            ..BrowserConfig::default()
        },
        respect_robots_txt: false,
        retry_count: 0,
        ..CrawlConfig::builder().allow_private_networks(true).build()
    }
}

struct AuthenticatedSpaResponder {
    expected_cookie: &'static str,
    forbidden_cookie: &'static str,
    spa_html: &'static str,
}

impl Respond for AuthenticatedSpaResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let cookie_header = request
            .headers
            .get("cookie")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if cookie_header.contains(self.expected_cookie) && !cookie_header.contains(self.forbidden_cookie) {
            ResponseTemplate::new(200).set_body_raw(self.spa_html, "text/html")
        } else {
            ResponseTemplate::new(401).set_body_raw("<p>unauthorized</p>", "text/html")
        }
    }
}

async fn mount_cookie_redirect_spa(site: &MockServer) {
    // ~keep The script writes `document.cookie` into the DOM so the test verifies both JS
    // ~keep execution and that the `HttpOnly` session cookie was not exposed to script.
    const AUTH_SPA_HTML: &str = r#"<div id="root"></div><script>document.getElementById("root").innerHTML = "<p>authed:" + document.cookie + "</p>"</script>"#;
    Mock::given(method("GET"))
        .and(path("/start"))
        .respond_with(
            ResponseTemplate::new(302)
                .append_header("set-cookie", "session=valid-token; Path=/app; HttpOnly")
                .append_header("set-cookie", "other=wrong-path; Path=/other; HttpOnly")
                .append_header("location", "/app"),
        )
        .mount(site)
        .await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(AuthenticatedSpaResponder {
            expected_cookie: "session=valid-token",
            forbidden_cookie: "other=wrong-path",
            spa_html: AUTH_SPA_HTML,
        })
        .mount(site)
        .await;
}

/// Finding 1 (native): a standalone `BrowserMode::Auto` scrape with `cookies_enabled` must
/// seed the native render backend with session cookies set during HTTP redirects, preserving
/// cookie path and `HttpOnly` scope.
#[cfg(feature = "browser-native")]
#[tokio::test]
async fn auto_mode_preserves_http_session_cookies_across_redirect_native() {
    let site = MockServer::start().await;
    mount_cookie_redirect_spa(&site).await;

    let mut config = native_auto_config();
    config.cookies_enabled = true;
    let engine = create_engine(Some(config)).expect("engine builds");

    let result = scrape(&engine, &format!("{}/start", site.uri()))
        .await
        .expect("standalone scrape succeeds");

    assert!(result.browser_used, "expected native browser to render /app");
    assert_eq!(result.status_code, 200);
    assert_eq!(result.final_url, format!("{}/app", site.uri()));
    assert!(
        result.html.contains("<p>authed:</p>"),
        "expected authenticated render with HttpOnly hidden from document.cookie, got: {}",
        result.html
    );
    assert_eq!(count_requests_at(&site, "/start").await, 1);
    assert_eq!(count_requests_at(&site, "/app").await, 2);
}

/// Finding 1 (chromiumoxide): a standalone `BrowserMode::Auto` scrape with `cookies_enabled`
/// must seed Chrome with session cookies set during HTTP redirects, preserving cookie path
/// and `HttpOnly` scope.
#[tokio::test]
async fn auto_mode_preserves_http_session_cookies_across_redirect_chromiumoxide() {
    let test_name = "auto_mode_preserves_http_session_cookies_across_redirect_chromiumoxide";
    if !chrome_available(test_name) {
        return;
    }

    let site = MockServer::start().await;
    mount_cookie_redirect_spa(&site).await;

    let mut config = config_with_mode(BrowserMode::Auto);
    config.cookies_enabled = true;
    let engine = create_engine(Some(config)).expect("engine builds");

    let result = match scrape(&engine, &format!("{}/start", site.uri())).await {
        Ok(result) => result,
        Err(error) if chrome_missing(test_name, &error) => return,
        Err(error) => panic!("{test_name}: {error:?}"),
    };

    assert!(result.browser_used, "{test_name}: expected Chrome to render /app");
    assert_eq!(result.status_code, 200);
    assert_eq!(result.final_url, format!("{}/app", site.uri()));
    assert!(
        result.html.contains("<p>authed:</p>"),
        "{test_name}: expected authenticated render with HttpOnly hidden from document.cookie, got: {}",
        result.html
    );
    assert_eq!(count_requests_at(&site, "/start").await, 1);
    assert_eq!(count_requests_at(&site, "/app").await, 2);
}

/// Finding 2: on the native backend, an unfinished redirect (e.g. a 302 self-redirect with
/// `max_redirects = 0`) during the Auto JS re-fetch must be rejected so Auto retains the
/// original HTTP 200 result instead of returning status 302 with `browser_used = true`.
#[cfg(feature = "browser-native")]
#[tokio::test]
async fn auto_mode_native_rejects_unfinished_redirect_and_keeps_http_result() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ISSUE_SPA_HTML, "text/html"))
        .up_to_n_times(1)
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(ResponseTemplate::new(302).append_header("location", "/page"))
        .mount(&site)
        .await;

    let mut config = native_auto_config();
    config.max_redirects = 0;
    let engine = create_engine(Some(config)).expect("engine builds");

    let result = scrape(&engine, &format!("{}/page", site.uri()))
        .await
        .expect("Auto fallback must retain the original HTTP 200");

    assert_eq!(result.status_code, 200, "must keep HTTP 200 instead of unfollowed 302");
    assert!(
        !result.browser_used,
        "failed native render must fall back to HTTP result"
    );
    assert!(result.html.contains(r#"id="root""#));
    assert_eq!(count_requests_at(&site, "/page").await, 2);
}

/// Finding 3: on the native backend, an SSRF refusal on a redirect during the Auto JS re-fetch
/// must propagate as `CrawlError::SsrfPolicyViolation` instead of falling back to HTTP.
#[cfg(feature = "browser-native")]
#[tokio::test]
async fn auto_mode_native_propagates_ssrf_refusal_on_browser_refetch() {
    let site = MockServer::start().await;
    let denied = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("<p>secret</p>", "text/html"))
        .mount(&denied)
        .await;

    let denied_target = format!("http://127.0.0.1:{}/secret", denied.address().port());
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ISSUE_SPA_HTML, "text/html"))
        .up_to_n_times(1)
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(ResponseTemplate::new(302).append_header("location", denied_target))
        .mount(&site)
        .await;

    let config = CrawlConfig {
        browser: BrowserConfig {
            backend: BrowserBackend::Native,
            mode: BrowserMode::Auto,
            timeout: Duration::from_secs(20),
            ..BrowserConfig::default()
        },
        respect_robots_txt: false,
        retry_count: 0,
        ..CrawlConfig::builder()
            .ssrf_allowlist_host(HostMatcher::exact("localhost"))
            .build()
    };
    let engine = create_engine(Some(config)).expect("engine builds");

    let target = format!("http://localhost:{}/page", site.address().port());
    let error = scrape(&engine, &target)
        .await
        .expect_err("SSRF refusal on browser re-fetch must not be swallowed");

    assert!(
        matches!(error, CrawlError::SsrfPolicyViolation { .. }),
        "expected CrawlError::SsrfPolicyViolation, got {error:?}"
    );
    assert!(
        denied
            .received_requests()
            .await
            .expect("wiremock records requests")
            .is_empty(),
        "denied SSRF target must never receive a request"
    );
}

/// Finding 3 (subresource contrast): report-only subresource SSRF refusals during the native
/// Auto JS re-fetch must still succeed and record the refused URL without failing the page.
#[cfg(feature = "browser-native")]
#[tokio::test]
async fn auto_mode_native_keeps_subresource_ssrf_refusals_report_only() {
    let site = MockServer::start().await;
    let denied = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("// denied", "application/javascript"))
        .mount(&denied)
        .await;

    let denied_script = format!("http://127.0.0.1:{}/denied.js", denied.address().port());
    let spa_with_denied_subresource = format!(
        r#"<html><head><script src={denied_script:?}></script></head><body><div id="root"></div><script>document.getElementById("root").innerHTML = "<p>rendered</p>"</script></body></html>"#
    );
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(spa_with_denied_subresource, "text/html"))
        .mount(&site)
        .await;

    let config = CrawlConfig {
        browser: BrowserConfig {
            backend: BrowserBackend::Native,
            mode: BrowserMode::Auto,
            timeout: Duration::from_secs(20),
            ..BrowserConfig::default()
        },
        respect_robots_txt: false,
        retry_count: 0,
        ..CrawlConfig::builder()
            .ssrf_allowlist_host(HostMatcher::exact("localhost"))
            .build()
    };
    let engine = create_engine(Some(config)).expect("engine builds");

    let target = format!("http://localhost:{}/page", site.address().port());
    let result = scrape(&engine, &target)
        .await
        .expect("report-only subresource SSRF refusal must not fail the page");

    assert!(result.browser_used);
    assert!(result.html.contains(r#"<div id="root"><p>rendered</p></div>"#));
    assert!(
        result.ssrf_refused_urls.contains(&denied_script),
        "expected refused subresource URL in {:?}",
        result.ssrf_refused_urls
    );
    assert!(
        denied
            .received_requests()
            .await
            .expect("wiremock records requests")
            .is_empty(),
        "denied subresource target must never receive a request"
    );
}

async fn mount_redirect_budget_site(site: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/start"))
        .respond_with(ResponseTemplate::new(302).append_header("location", "/app"))
        .mount(site)
        .await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ISSUE_SPA_HTML, "text/html"))
        .up_to_n_times(1)
        .mount(site)
        .await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ResponseTemplate::new(302).append_header("location", "/step2"))
        .mount(site)
        .await;
    Mock::given(method("GET"))
        .and(path("/step2"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("<p>should-not-follow</p>", "text/html"))
        .mount(site)
        .await;
}

/// Finding 4 (native): redirects consumed during the HTTP fetch must be deducted from the
/// redirect budget passed to the native Auto JS render (both `scrape` and `batch_scrape`).
#[cfg(feature = "browser-native")]
#[tokio::test]
async fn auto_mode_passes_remaining_redirect_budget_to_browser_render_native() {
    for via_batch in [false, true] {
        let site = MockServer::start().await;
        mount_redirect_budget_site(&site).await;

        let mut config = native_auto_config();
        config.max_redirects = 1;
        let start_url = format!("{}/start", site.uri());
        let result = if via_batch {
            let engine = CrawlEngine::builder().config(config).build().expect("engine builds");
            let mut batch = engine.batch_scrape(&[start_url.as_str()]).await;
            assert_eq!(batch.len(), 1);
            batch
                .pop()
                .expect("one item")
                .1
                .expect("batch Auto fallback retains HTTP 200")
        } else {
            let engine = create_engine(Some(config)).expect("engine builds");
            scrape(&engine, &start_url)
                .await
                .expect("scrape Auto fallback retains HTTP 200")
        };

        assert_eq!(result.status_code, 200, "via_batch={via_batch}");
        assert!(
            !result.browser_used,
            "via_batch={via_batch}: exhausted redirect budget must prevent browser redirect"
        );
        assert_eq!(result.final_url, format!("{}/app", site.uri()));
        assert_eq!(
            count_requests_at(&site, "/app").await,
            2,
            "via_batch={via_batch}: the browser must have asked for the page"
        );
        assert_eq!(
            count_requests_at(&site, "/step2").await,
            0,
            "via_batch={via_batch}: browser must not follow redirect past remaining budget"
        );
    }
}

/// Finding 4 (chromiumoxide): redirects consumed during the HTTP fetch must be deducted from
/// the redirect budget passed to Chrome for the Auto JS render.
#[tokio::test]
async fn auto_mode_passes_remaining_redirect_budget_to_browser_render_chromiumoxide() {
    let test_name = "auto_mode_passes_remaining_redirect_budget_to_browser_render_chromiumoxide";
    if !chrome_available(test_name) {
        return;
    }

    let site = MockServer::start().await;
    mount_redirect_budget_site(&site).await;

    let mut config = config_with_mode(BrowserMode::Auto);
    config.max_redirects = 1;
    let engine = create_engine(Some(config)).expect("engine builds");

    let result = match scrape(&engine, &format!("{}/start", site.uri())).await {
        Ok(result) => result,
        Err(error) if chrome_missing(test_name, &error) => return,
        Err(error) => panic!("{test_name}: {error:?}"),
    };

    assert_eq!(result.status_code, 200);
    assert!(
        !result.browser_used,
        "{test_name}: exhausted redirect budget must prevent browser redirect"
    );
    assert_eq!(result.final_url, format!("{}/app", site.uri()));
    assert_eq!(
        count_requests_at(&site, "/app").await,
        2,
        "{test_name}: Chrome must have asked for the page"
    );
    assert_eq!(
        count_requests_at(&site, "/step2").await,
        0,
        "{test_name}: Chrome must not follow redirect past remaining budget"
    );
}

#[derive(Clone, Default)]
struct LogCapture(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogCapture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The error for a refused browser render names the page URL, so the warning must not print it.
#[tokio::test]
async fn auto_mode_fallback_warning_omits_query_values_from_the_browser_error() {
    let test_name = "auto_mode_fallback_warning_omits_query_values_from_the_browser_error";
    if !chrome_available(test_name) {
        return;
    }

    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ISSUE_SPA_HTML, "text/html"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ResponseTemplate::new(500).set_body_raw("<p>refused</p>", "text/html"))
        .with_priority(2)
        .mount(&site)
        .await;

    let engine = create_engine(Some(config_with_mode(BrowserMode::Auto))).expect("engine builds");
    let logs = LogCapture::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();

    let url = format!("{}/app?token=super-secret-token", site.uri());
    let result = scrape(&engine, &url)
        .with_subscriber(subscriber)
        .await
        .expect("the HTTP result is returned");

    assert!(!result.browser_used, "{test_name}");
    assert_eq!(
        count_requests_at(&site, "/app").await,
        2,
        "{test_name}: Chrome must have asked"
    );
    let output = String::from_utf8(logs.0.lock().unwrap().clone()).expect("UTF-8 logs");
    assert!(
        output.contains("BrowserMode::Auto JS render fallback failed"),
        "{test_name}: expected the fallback warning, got: {output}"
    );
    assert!(
        !output.contains("super-secret-token"),
        "{test_name}: warning log must not leak query values, got: {output}"
    );
}

/// Finding 5: the Auto fallback warning must keep the warning while omitting sensitive query
/// values (and credentials) from the logged URL.
#[tokio::test]
async fn auto_mode_fallback_warning_omits_query_values_and_credentials() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ISSUE_SPA_HTML, "text/html"))
        .mount(&site)
        .await;

    let mut config = config_with_mode(BrowserMode::Auto);
    config.browser.endpoint = Some(format!("ws://127.0.0.1:{}/devtools/browser/test", unused_local_port()));
    let engine = create_engine(Some(config)).expect("engine builds");

    let logs = LogCapture::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();

    let url = format!("{}/app?token=super-secret-token&api_key=my-secret-key", site.uri());
    let result = scrape(&engine, &url)
        .with_subscriber(subscriber)
        .await
        .expect("failed browser fallback returns HTTP result");

    assert!(!result.browser_used);
    let output = String::from_utf8(logs.0.lock().unwrap().clone()).expect("UTF-8 logs");
    assert!(
        output.contains("BrowserMode::Auto JS render fallback failed"),
        "expected fallback warning in logs, got: {output}"
    );
    assert!(
        output.contains("/app"),
        "expected route path to remain visible in warning, got: {output}"
    );
    assert!(
        !output.contains("super-secret-token") && !output.contains("my-secret-key"),
        "warning log must not leak query values, got: {output}"
    );
}

/// Finding 1 (integration): a configured external Chromiumoxide endpoint must receive ONLY
/// HTTP-store cookies of the scraped URL's site via `Storage.setCookies`: cookies for other
/// paths, which subrequests may need, and none of an unrelated host.
#[tokio::test]
async fn auto_mode_chromiumoxide_endpoint_seeds_only_in_scope_cookies() {
    use async_tungstenite::tungstenite::Message;
    use futures::StreamExt as _;

    let test_name = "auto_mode_chromiumoxide_endpoint_seeds_only_in_scope_cookies";
    let Some(browser_config) =
        expect_chrome_or_skip(test_name, chromiumoxide::browser::BrowserConfig::builder().build())
    else {
        return;
    };
    let (mut browser, mut handler) = match chromiumoxide::browser::Browser::launch(browser_config).await {
        Ok(launched) => launched,
        Err(error) if is_missing_chrome_message(&error.to_string()) => {
            announce_chrome_skip(test_name, &error.to_string());
            return;
        }
        Err(error) => panic!("{test_name}: failed to launch Chrome: {error:?}"),
    };
    let handler_task = tokio::spawn(async move { while handler.next().await.is_some() {} });
    let upstream_ws = browser.websocket_address().to_owned();

    let recorded_cookies: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind CDP relay");
    let relay_url = format!(
        "ws://{}/devtools/browser/relay",
        listener.local_addr().expect("relay addr")
    );
    let recorded_for_relay = Arc::clone(&recorded_cookies);
    let relay_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let upstream = upstream_ws.clone();
            let recorded = Arc::clone(&recorded_for_relay);
            tokio::spawn(async move {
                let Ok(client) = async_tungstenite::tokio::accept_async(stream).await else {
                    return;
                };
                let Ok((chrome, _)) = async_tungstenite::tokio::connect_async(upstream.as_str()).await else {
                    return;
                };
                let (mut to_client, mut from_client) = client.split();
                let (mut to_chrome, mut from_chrome) = chrome.split();
                let up = tokio::spawn(async move {
                    while let Some(Ok(message)) = from_client.next().await {
                        if let Message::Text(text) = &message
                            && let Ok(value) = serde_json::from_str::<serde_json::Value>(text)
                            && value["method"] == "Storage.setCookies"
                            && let Some(cookies) = value["params"]["cookies"].as_array()
                        {
                            recorded.lock().unwrap().extend(cookies.iter().cloned());
                        }
                        if to_chrome.send(message).await.is_err() {
                            break;
                        }
                    }
                });
                while let Some(Ok(message)) = from_chrome.next().await {
                    if to_client.send(message).await.is_err() {
                        break;
                    }
                }
                up.abort();
            });
        }
    });

    let other_site = MockServer::start().await;
    let prose = "Server-rendered page on an unrelated host with plenty of text. ".repeat(8);
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200)
                .append_header("set-cookie", "foreign=secret-other-host; Path=/")
                .set_body_raw(format!("<html><body><p>{prose}</p></body></html>"), "text/html"),
        )
        .mount(&other_site)
        .await;

    let target_site = MockServer::start().await;
    mount_cookie_redirect_spa(&target_site).await;

    let mut config = config_with_mode(BrowserMode::Auto);
    config.cookies_enabled = true;
    config.browser.endpoint = Some(relay_url);
    let engine = create_engine(Some(config)).expect("engine builds");

    // 1. Seed the engine's HTTP store with a cookie on 127.0.0.1 (different host than localhost).
    let foreign_res = scrape(&engine, &format!("http://127.0.0.1:{}/", other_site.address().port()))
        .await
        .expect("foreign host scrape succeeds");
    assert!(!foreign_res.browser_used);

    // 2. Scrape the SPA on localhost, which sets Path=/app and Path=/other cookies and redirects to /app.
    let target_url = format!("http://localhost:{}/start", target_site.address().port());
    let result = scrape(&engine, &target_url).await.expect("SPA scrape succeeds");

    relay_task.abort();
    let _ = browser.close().await;
    handler_task.abort();

    assert!(result.browser_used, "{test_name}: expected Chrome to render /app");
    assert!(
        result.html.contains("<p>authed:</p>"),
        "{test_name}: expected authenticated render, got: {}",
        result.html
    );

    let sent_names: Vec<String> = recorded_cookies
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str().map(str::to_owned))
        .collect();
    assert!(
        sent_names.iter().any(|name| name == "session"),
        "{test_name}: expected in-scope 'session' cookie to be seeded, got {sent_names:?}"
    );
    assert!(
        !sent_names.iter().any(|name| name == "foreign"),
        "{test_name}: unrelated-host cookie 'foreign' must not be sent to external endpoint: {sent_names:?}"
    );
    assert!(
        sent_names.iter().any(|name| name == "other"),
        "{test_name}: cookie 'other' of another path of the site must be seeded, got {sent_names:?}"
    );
}

/// Finding 2 (regression): native Auto rendering whose page executes a script navigation to
/// a signed URL must redact credentials, query parameters, and fragments from tracing logs.
#[cfg(feature = "browser-native")]
#[tokio::test]
async fn auto_mode_native_script_navigation_logs_redact_query_and_fragment() {
    let site = MockServer::start().await;
    let spa_nav_html = r#"<div id="root"></div><script>window.location.href = "/signed?sig=top-secret-signature#secret-frag";</script>"#;
    Mock::given(method("GET"))
        .and(path("/start"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(spa_nav_html, "text/html"))
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/signed"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "<html><body><main><p>Signed document rendered cleanly.</p></main></body></html>",
            "text/html",
        ))
        .mount(&site)
        .await;

    let engine = create_engine(Some(native_auto_config())).expect("engine builds");

    let logs = LogCapture::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();

    let start_url = format!("{}/start?init=initial-secret#init-frag", site.uri());
    let result = scrape(&engine, &start_url)
        .with_subscriber(subscriber)
        .await
        .expect("native Auto scrape succeeds");

    assert!(result.browser_used);
    assert!(
        result.html.contains("Signed document rendered cleanly."),
        "expected signed destination HTML, got: {}",
        result.html
    );

    let output = String::from_utf8(logs.0.lock().unwrap().clone()).expect("UTF-8 logs");
    let nav_line = output
        .lines()
        .find(|line| line.contains("JS-triggered navigation chain"))
        .unwrap_or_else(|| panic!("expected JS-triggered navigation chain log entry, got: {output}"));
    assert!(
        nav_line.contains("/start") && nav_line.contains("/signed"),
        "expected route paths to remain visible in navigation log, got: {nav_line}"
    );
    assert!(
        !nav_line.contains("initial-secret")
            && !nav_line.contains("init-frag")
            && !nav_line.contains("top-secret-signature")
            && !nav_line.contains("secret-frag"),
        "navigation chain log must not disclose query parameters or fragments, got: {nav_line}"
    );
    assert!(
        !output.contains("top-secret-signature") && !output.contains("secret-frag"),
        "signed navigation target query/fragment must not appear anywhere in logs, got: {output}"
    );
}

async fn mount_cookie_rotation_site(site: &MockServer) {
    const ROTATING_SPA_HTML: &str = r#"<div id="root"></div><script>document.cookie = "js_cookie=from-js; Path=/"; document.getElementById("root").innerHTML = "<p>rotated</p>"</script>"#;
    let prose = "Follow-up server-rendered page with plenty of readable content so Auto uses HTTP. ".repeat(8);

    Mock::given(method("GET"))
        .and(path("/start"))
        .respond_with(
            ResponseTemplate::new(302)
                .append_header("set-cookie", "session=old; Path=/; HttpOnly")
                .append_header("set-cookie", "dropme=gone; Path=/")
                .append_header("set-cookie", "keep=still-here; Path=/")
                .append_header("location", "/app"),
        )
        .mount(site)
        .await;
    // First /app hit (HTTP fetch): requires session=old, returns SPA shell without rotating.
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ROTATING_SPA_HTML, "text/html"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(site)
        .await;
    // Second /app hit (Auto browser render): rotates session=old -> session=new and deletes dropme.
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(
            ResponseTemplate::new(200)
                .append_header("set-cookie", "session=new; Path=/; HttpOnly")
                .append_header("set-cookie", "dropme=; Path=/; Max-Age=0")
                .set_body_raw(ROTATING_SPA_HTML, "text/html"),
        )
        .with_priority(2)
        .mount(site)
        .await;
    Mock::given(method("GET"))
        .and(path("/after"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(format!("<html><body><p>{prose}</p></body></html>"), "text/html"),
        )
        .mount(site)
        .await;
}

/// Finding 3 (native): when a native Auto render rotates, adds, or deletes cookies, those
/// changes must be merged back into the engine's HTTP cookie store so subsequent HTTP
/// requests send the updated session.
#[cfg(feature = "browser-native")]
#[tokio::test]
async fn auto_mode_native_merges_rotated_and_deleted_cookies_back_to_http_store() {
    let site = MockServer::start().await;
    mount_cookie_rotation_site(&site).await;

    let mut config = native_auto_config();
    config.cookies_enabled = true;
    let engine = create_engine(Some(config)).expect("engine builds");

    let first = scrape(&engine, &format!("{}/start", site.uri()))
        .await
        .expect("initial Auto scrape succeeds");
    assert!(first.browser_used);
    assert!(first.html.contains("<p>rotated</p>"));

    let second = scrape(&engine, &format!("{}/after", site.uri()))
        .await
        .expect("follow-up HTTP scrape succeeds");
    assert!(!second.browser_used, "follow-up non-JS page must use plain HTTP");

    let after_cookie_header = site
        .received_requests()
        .await
        .expect("wiremock records requests")
        .into_iter()
        .find(|req| req.url.path() == "/after")
        .expect("recorded /after request")
        .headers
        .get("cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();

    assert!(
        after_cookie_header.contains("session=new"),
        "expected rotated session=new on follow-up HTTP request, got: {after_cookie_header:?}"
    );
    assert!(
        after_cookie_header.contains("keep=still-here"),
        "expected untouched cookie to survive, got: {after_cookie_header:?}"
    );
    assert!(
        after_cookie_header.contains("js_cookie=from-js"),
        "expected document.cookie addition to be merged back, got: {after_cookie_header:?}"
    );
    assert!(
        !after_cookie_header.contains("session=old"),
        "old rotated session must not be sent, got: {after_cookie_header:?}"
    );
    assert!(
        !after_cookie_header.contains("dropme="),
        "deleted cookie must not be sent, got: {after_cookie_header:?}"
    );
}

/// Finding 3 (error-status guard): when a native Auto render returns a non-2xx status and
/// is discarded in favour of the HTTP result, cookies set by that unused error response
/// must NOT overwrite the engine's HTTP cookie store.
#[cfg(feature = "browser-native")]
#[tokio::test]
async fn auto_mode_native_error_render_does_not_overwrite_http_cookies() {
    let site = MockServer::start().await;
    let prose = "Follow-up server-rendered page with plenty of readable content so Auto uses HTTP. ".repeat(8);

    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(
            ResponseTemplate::new(200)
                .append_header("set-cookie", "session=old; Path=/; HttpOnly")
                .set_body_raw(ISSUE_SPA_HTML, "text/html"),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(
            ResponseTemplate::new(500)
                .append_header("set-cookie", "session=bad; Path=/; HttpOnly")
                .set_body_raw("<p>error</p>", "text/html"),
        )
        .with_priority(2)
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/after"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(format!("<html><body><p>{prose}</p></body></html>"), "text/html"),
        )
        .mount(&site)
        .await;

    let mut config = native_auto_config();
    config.cookies_enabled = true;
    config.soft_http_errors = true;
    let engine = create_engine(Some(config)).expect("engine builds");

    let first = scrape(&engine, &format!("{}/app", site.uri()))
        .await
        .expect("HTTP fallback result returned");
    assert_eq!(first.status_code, 200);
    assert!(!first.browser_used);

    let second = scrape(&engine, &format!("{}/after", site.uri()))
        .await
        .expect("follow-up HTTP scrape succeeds");
    assert!(!second.browser_used);

    let after_cookie_header = site
        .received_requests()
        .await
        .expect("wiremock records requests")
        .into_iter()
        .find(|req| req.url.path() == "/after")
        .expect("recorded /after request")
        .headers
        .get("cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(
        after_cookie_header.contains("session=old") && !after_cookie_header.contains("session=bad"),
        "discarded 500 render must not overwrite session=old, got: {after_cookie_header:?}"
    );
}

/// Finding 3 (chromiumoxide): when a Chromiumoxide Auto render rotates, adds, or deletes
/// cookies, those changes must be merged back into the engine's HTTP cookie store so
/// subsequent HTTP requests send the updated session.
#[tokio::test]
async fn auto_mode_chromiumoxide_merges_rotated_and_deleted_cookies_back_to_http_store() {
    let test_name = "auto_mode_chromiumoxide_merges_rotated_and_deleted_cookies_back_to_http_store";
    if !chrome_available(test_name) {
        return;
    }

    let site = MockServer::start().await;
    mount_cookie_rotation_site(&site).await;

    let mut config = config_with_mode(BrowserMode::Auto);
    config.cookies_enabled = true;
    let engine = create_engine(Some(config)).expect("engine builds");

    let first = match scrape(&engine, &format!("{}/start", site.uri())).await {
        Ok(result) => result,
        Err(error) if chrome_missing(test_name, &error) => return,
        Err(error) => panic!("{test_name}: {error:?}"),
    };
    assert!(first.browser_used, "{test_name}: expected Chrome to render /app");
    assert!(first.html.contains("<p>rotated</p>"));

    let second = scrape(&engine, &format!("{}/after", site.uri()))
        .await
        .expect("follow-up HTTP scrape succeeds");
    assert!(!second.browser_used, "{test_name}: follow-up non-JS page must use HTTP");

    let after_cookie_header = site
        .received_requests()
        .await
        .expect("wiremock records requests")
        .into_iter()
        .find(|req| req.url.path() == "/after")
        .expect("recorded /after request")
        .headers
        .get("cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();

    assert!(
        after_cookie_header.contains("session=new"),
        "{test_name}: expected rotated session=new on follow-up HTTP request, got: {after_cookie_header:?}"
    );
    assert!(
        after_cookie_header.contains("keep=still-here"),
        "{test_name}: expected untouched cookie to survive, got: {after_cookie_header:?}"
    );
    assert!(
        after_cookie_header.contains("js_cookie=from-js"),
        "{test_name}: expected document.cookie addition to be merged back, got: {after_cookie_header:?}"
    );
    assert!(
        !after_cookie_header.contains("session=old"),
        "{test_name}: old rotated session must not be sent, got: {after_cookie_header:?}"
    );
    assert!(
        !after_cookie_header.contains("dropme="),
        "{test_name}: deleted cookie must not be sent, got: {after_cookie_header:?}"
    );
}
