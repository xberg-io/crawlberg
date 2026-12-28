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
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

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
