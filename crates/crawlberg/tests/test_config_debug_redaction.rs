//! Secrets a caller puts into a config must not reach `Debug` output, compact or pretty.

use std::collections::HashMap;

use crawlberg::{AuthConfig, BrowserConfig, CookieInfo, CrawlConfig, ProxyConfig};

const SECRET: &str = "sk-live-9f8e7d6c5b4a";

fn assert_hidden(what: &str, compact: String, pretty: String) {
    for rendered in [compact, pretty] {
        assert!(!rendered.contains(SECRET), "{what} printed the secret: {rendered}");
    }
}

fn every_auth_config() -> Vec<AuthConfig> {
    vec![
        AuthConfig::Basic {
            username: "user".into(),
            password: SECRET.into(),
        },
        AuthConfig::Bearer { token: SECRET.into() },
        AuthConfig::Header {
            name: "X-Api-Key".into(),
            value: SECRET.into(),
        },
    ]
}

fn secret_proxy() -> ProxyConfig {
    ProxyConfig {
        url: format!("http://user:{SECRET}@proxy.internal:8080"),
        username: Some("user".into()),
        password: Some(SECRET.into()),
    }
}

fn secret_browser_config() -> BrowserConfig {
    BrowserConfig {
        endpoint: Some(format!("wss://{SECRET}.chrome.example.com/devtools?token={SECRET}")),
        proxy: Some(secret_proxy()),
        eval_script: Some(secret_script()),
        endpoint_headers: Some(secret_endpoint_headers()),
        ..BrowserConfig::default()
    }
}

fn secret_endpoint_headers() -> HashMap<String, String> {
    HashMap::from([("Authorization".to_owned(), format!("Bearer {SECRET}"))])
}

fn secret_script() -> String {
    format!("fetch('/api?key={SECRET}')")
}

#[test]
fn crawl_config_debug_hides_every_secret_field() {
    for auth in every_auth_config() {
        let config = CrawlConfig {
            custom_headers: HashMap::from([("Authorization".to_owned(), format!("Bearer {SECRET}"))]),
            auth: Some(auth),
            proxy: Some(secret_proxy()),
            browser: secret_browser_config(),
            ..CrawlConfig::default()
        };
        assert_hidden("CrawlConfig", format!("{config:?}"), format!("{config:#?}"));
        let compact = format!("{config:?}");
        assert!(
            compact.contains(r#"custom_headers: {"Authorization": "***"}"#),
            "header name must stay visible: {compact}"
        );
    }
}

#[test]
fn crawl_config_debug_shows_the_url_filter_target() {
    let config = CrawlConfig {
        path_patterns_match_url: true,
        ..CrawlConfig::default()
    };
    let compact = format!("{config:?}");
    assert!(
        compact.contains("path_patterns_match_url: true"),
        "the full-URL filter setting must be visible: {compact}"
    );
}

#[test]
fn browser_config_debug_prints_only_the_endpoint_origin() {
    let config = secret_browser_config();
    assert_hidden("BrowserConfig", format!("{config:?}"), format!("{config:#?}"));
    let compact = format!("{config:?}");
    assert!(
        compact.contains(r#"endpoint: Some("wss://***.***.example.com")"#),
        "only the endpoint origin may print, with each host label left of the last two hidden: {compact}"
    );
    assert!(
        compact.contains(r#"endpoint_headers: Some({"Authorization": "***"})"#),
        "header name must stay visible: {compact}"
    );
    let script = format!(r#"eval_script: Some("*** ({} bytes)")"#, secret_script().len());
    assert!(
        compact.contains(&script),
        "eval_script must print as set, with its length: {compact}"
    );
}

/// The canonical CDP endpoint carries its capability in the **path**, not the query:
/// `ws://host:9222/devtools/browser/<GUID>`. Anyone holding that GUID drives the browser.
#[test]
fn browser_config_debug_hides_a_cdp_endpoint_path_token() {
    let config = BrowserConfig {
        endpoint: Some(format!("ws://127.0.0.1:9222/devtools/browser/{SECRET}")),
        ..BrowserConfig::default()
    };
    assert_hidden("BrowserConfig", format!("{config:?}"), format!("{config:#?}"));
    let compact = format!("{config:?}");
    assert!(
        compact.contains(r#"endpoint: Some("ws://127.0.0.1:9222")"#),
        "the port must stay visible and the path token must not: {compact}"
    );
}

/// An endpoint the URL parser rejects must not be echoed either — the helper fails closed.
#[test]
fn browser_config_debug_fails_closed_on_an_unparseable_endpoint() {
    let config = BrowserConfig {
        endpoint: Some(format!("chrome.internal:9222/devtools/browser/{SECRET}")),
        ..BrowserConfig::default()
    };
    assert_hidden("BrowserConfig", format!("{config:?}"), format!("{config:#?}"));
    let compact = format!("{config:?}");
    assert!(
        compact.contains(r#"endpoint: Some("***")"#),
        "an unparseable endpoint must print as the placeholder: {compact}"
    );
}

#[test]
fn cookie_info_debug_hides_the_value() {
    let cookie = CookieInfo {
        name: "session".into(),
        value: SECRET.into(),
        domain: Some("example.com".into()),
        path: None,
    };
    assert_hidden("CookieInfo", format!("{cookie:?}"), format!("{cookie:#?}"));
    assert_eq!(
        format!("{cookie:?}"),
        r#"CookieInfo { name: "session", value: Some("***"), domain: Some("example.com"), path: None }"#
    );
}

#[cfg(feature = "browser-chromiumoxide")]
#[test]
fn browser_pool_config_debug_prints_only_the_endpoint_origin() {
    let config = crawlberg::browser_pool::BrowserPoolConfig {
        browser_endpoint: Some(format!(
            "ws://user:{SECRET}@{SECRET}.chrome.internal:9222/devtools/browser/{SECRET}?token={SECRET}"
        )),
        endpoint_headers: Some(secret_endpoint_headers()),
        ..Default::default()
    };
    assert_hidden("BrowserPoolConfig", format!("{config:?}"), format!("{config:#?}"));
    let compact = format!("{config:?}");
    assert!(
        compact.contains(r#"browser_endpoint: Some("ws://***.chrome.internal:9222")"#),
        "only the origin may print, with each host label left of the last two hidden: {compact}"
    );
}

/// A flag without a credential, and a `--proxy-server` flag whose value carries one.
fn secret_chrome_args() -> Vec<String> {
    vec![
        "--lang=fr".into(),
        format!("--proxy-server=http://user:{SECRET}@proxy.internal:8080"),
    ]
}

#[test]
fn browser_config_debug_shows_the_chrome_binary_and_only_the_number_of_flags() {
    let config = BrowserConfig {
        chrome_path: Some("/opt/chrome/chrome".into()),
        chrome_args: secret_chrome_args(),
        ..BrowserConfig::default()
    };
    assert_hidden("BrowserConfig", format!("{config:?}"), format!("{config:#?}"));
    let compact = format!("{config:?}");
    assert!(
        compact.contains(r#"chrome_path: Some("/opt/chrome/chrome")"#)
            && compact.contains("chrome_args: 2 flags")
            && !compact.contains("--lang=fr"),
        "the Chrome binary must print, and the flags only as a count: {compact}"
    );
}

#[test]
fn crawl_config_debug_shows_only_the_number_of_chrome_flags() {
    let config = CrawlConfig {
        browser: BrowserConfig {
            chrome_args: secret_chrome_args(),
            ..BrowserConfig::default()
        },
        ..CrawlConfig::default()
    };
    assert_hidden("CrawlConfig", format!("{config:?}"), format!("{config:#?}"));
    let compact = format!("{config:?}");
    assert!(
        compact.contains("chrome_args: 2 flags") && !compact.contains("--lang=fr"),
        "the Chrome flags must print only as a count: {compact}"
    );
}

#[cfg(feature = "browser-chromiumoxide")]
#[test]
fn browser_pool_config_debug_shows_the_chrome_binary_and_flags() {
    let config = crawlberg::browser_pool::BrowserPoolConfig {
        chrome_path: Some("/opt/chrome/chrome".into()),
        chrome_args: vec!["--lang=fr".into()],
        ..Default::default()
    };
    let compact = format!("{config:?}");
    assert!(
        compact.contains(r#"chrome_path: Some("/opt/chrome/chrome")"#)
            && compact.contains(r#"chrome_args: ["--lang=fr"]"#),
        "the Chrome binary and flags must print: {compact}"
    );
}

#[cfg(feature = "browser")]
#[test]
fn session_key_debug_hides_proxy_credentials() {
    let proxy = format!("http://user:{SECRET}@{SECRET}.proxy.internal:8080/route?token={SECRET}");
    let key = crawlberg::browser_session_pool::SessionKey::from_url("https://example.com/", Some(&proxy)).unwrap();
    assert_hidden("SessionKey", format!("{key:?}"), format!("{key:#?}"));
    let compact = format!("{key:?}");
    assert!(
        compact.contains(r#"proxy: Some("http://***.proxy.internal:8080")"#),
        "only the proxy URL's origin may print, with each host label left of the last two hidden: {compact}"
    );
}

#[test]
fn static_proxy_provider_debug_prints_only_each_url_origin() {
    let provider = crawlberg::StaticProxyProvider::new(vec![ProxyConfig {
        url: format!("http://proxy.internal:8080/route?token={SECRET}"),
        username: None,
        password: None,
    }]);
    assert_hidden("StaticProxyProvider", format!("{provider:?}"), format!("{provider:#?}"));
    let compact = format!("{provider:?}");
    assert!(
        compact.contains(r#""http://proxy.internal:8080""#),
        "only the proxy URL's origin may print: {compact}"
    );
}

#[test]
fn proxy_config_debug_prints_only_the_url_origin() {
    let proxy = ProxyConfig {
        url: format!("http://proxy.internal:8080/route/{SECRET}?token={SECRET}"),
        username: None,
        password: None,
    };
    assert_hidden("ProxyConfig", format!("{proxy:?}"), format!("{proxy:#?}"));
    let compact = format!("{proxy:?}");
    assert!(
        compact.contains(r#"url: "http://proxy.internal:8080""#),
        "only the proxy URL's origin may print: {compact}"
    );
}
