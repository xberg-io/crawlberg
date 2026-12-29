//! Native browser backend adapter — standalone module so it can be used both
//! when only `browser-native` is active and when the full `browser` feature is on.

use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::Duration;

use crawlberg_browser::adapter::{
    NativeBrowserExecutor, NativeCookie as NBCookie, NativeRenderState, NativeStoredCookie, ProxyCredentials,
    UpstreamProxy,
};
use tracing::Instrument as _;

use crate::error::CrawlError;
use crate::http::HttpResponse;
use crate::net::cookie::{CookieWrite, StoreSlot, plan_cookie_merge};
use crate::telemetry::attributes::{CRAWL_BROWSER_BACKEND, CRAWL_BROWSER_SESSION_ID, CRAWL_PAGES_RENDERED};
use crate::telemetry::metrics::registry;
use crate::types::{BrowserExtras, BrowserWait, CookieInfo, CrawlConfig, ResponseMeta};

/// Process-wide monotonic session counter for `crawl.browser.session_id`.
static NATIVE_SESSION_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Render `url` with the native backend. Returns the page, the URLs the SSRF policy refused for
/// requests the page sent, and the redirects the backend followed within `max_redirects`.
/// ~keep Only the browser tier in `browser.rs` calls it; a native scrape renders each
/// ~keep hop with `native_browser_render`.
#[cfg(any(feature = "browser-chromiumoxide", test))]
pub(crate) async fn native_browser_fetch(
    url: &str,
    config: &CrawlConfig,
    prior_cookies: Option<&[CookieInfo]>,
    native_executor: &NativeBrowserExecutor,
) -> Result<(HttpResponse, Vec<String>, usize, Option<String>), CrawlError> {
    let mut state = NativeRenderState::new(&to_native_cookies(prior_cookies));
    let (response, refused, redirects, charset, _) =
        native_browser_render(url, config, &mut state, native_executor).await?;
    Ok((response, refused, redirects, charset))
}

/// Render `url` with the native backend, retaining the cookie jar and previous document site in
/// `state` so separate refresh-hop renders behave as one browser navigation chain.
pub(crate) async fn native_browser_render(
    url: &str,
    config: &CrawlConfig,
    state: &mut NativeRenderState,
    native_executor: &NativeBrowserExecutor,
) -> Result<(HttpResponse, Vec<String>, usize, Option<String>, Vec<CookieInfo>), CrawlError> {
    let session_id = NATIVE_SESSION_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
    let session_id_str = session_id.to_string();

    let span = tracing::info_span!(
        "crawl.browser.session",
        { CRAWL_BROWSER_BACKEND } = "native",
        { CRAWL_BROWSER_SESSION_ID } = %session_id_str,
        { CRAWL_PAGES_RENDERED } = 1_i64,
    );

    registry().browser_sessions_active.add(1, &[]);
    struct SessionGuard;
    impl Drop for SessionGuard {
        fn drop(&mut self) {
            registry().browser_sessions_active.add(-1, &[]);
        }
    }
    let _guard = SessionGuard;

    native_browser_fetch_inner(url, config, state, native_executor)
        .instrument(span)
        .await
}

async fn native_browser_fetch_inner(
    url: &str,
    config: &CrawlConfig,
    state: &mut NativeRenderState,
    native_executor: &NativeBrowserExecutor,
) -> Result<(HttpResponse, Vec<String>, usize, Option<String>, Vec<CookieInfo>), CrawlError> {
    if config.browser.endpoint.is_some() {
        return Err(CrawlError::invalid_config(
            "browser.endpoint is only supported by the chromiumoxide backend",
        ));
    }

    crate::types::warn_ignored_launch_options(
        &config.browser,
        "the native browser backend is selected; it runs no Chrome process",
    );
    if config.browser_profile.is_some() {
        // ~keep The native backend runs deno_core/V8 in-process and spawns no Chrome
        // ~keep subprocess, so there is no `--user-data-dir` for a profile to configure.
        tracing::warn!(
            profile = config.browser_profile.as_deref().unwrap_or_default(),
            "browser_profile is ignored by the native browser backend; it has no Chrome \
             process or user-data-dir, so persistent profiles are chromiumoxide-only"
        );
    }

    let (ssrf, refused) = crate::net::browser_policy::recording_validator_for(&config.ssrf);
    let native_config = build_native_config(config, url, Vec::new(), ssrf)?;
    state.set_subdomain_headers(crate::net::credentials::native_subdomain_headers(config));

    let timeout = config.browser.timeout;
    let rendered = native_executor
        .render_url_with_state(url, &native_config, state)
        .await
        .map_err(|e| {
            if let crawlberg_browser::adapter::PageError::SsrfDenied(reason) = e {
                return CrawlError::ssrf_violation(url, reason);
            }
            let message = e.to_string();
            if message.contains("timed out") {
                CrawlError::browser_timeout(format!("browser timed out after {timeout:?}"))
            } else {
                CrawlError::browser_error(format!("native browser render failed: {message}"))
            }
        })?;

    if config.browser.wait == BrowserWait::Fixed {
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    if let Some(extra) = config.browser.extra_wait {
        tokio::time::sleep(extra).await;
    }

    let charset = rendered.charset;
    let status = rendered.status.unwrap_or(DEFAULT_RENDERED_STATUS);
    // ~keep The native backend parses even an empty body into a skeleton document. A status
    // ~keep that carries no document reports the empty body and the real content type, as the
    // ~keep HTTP fetch does.
    let no_document = crate::http::NO_DOCUMENT_STATUSES.contains(&status);
    let content_type = rendered.headers.get("content-type").cloned().unwrap_or_else(|| {
        if no_document {
            String::new()
        } else {
            DEFAULT_CONTENT_TYPE.to_owned()
        }
    });
    let body = if no_document { String::new() } else { rendered.html };
    let body_bytes = body.as_bytes().to_vec();

    let cookie_url = if rendered.final_url.is_empty() {
        url
    } else {
        &rendered.final_url
    };
    let result_cookies = native_result_cookies(&rendered.cookies, url, cookie_url, &rendered.headers);
    let extras = BrowserExtras {
        eval_result: rendered.eval_result,
        network_events: rendered
            .network_events
            .into_iter()
            .map(response_meta_from_event)
            .collect(),
        cookies: rendered.cookies.iter().cloned().map(cookie_info_from_native).collect(),
    };
    let refused = crate::net::browser_policy::take_refused(&refused);
    let response = HttpResponse {
        status,
        content_type,
        body,
        body_bytes,
        headers: rendered.headers.into_iter().map(|(k, v)| (k, vec![v])).collect(),
        browser_extras: Some(extras),
        final_url: if rendered.final_url.is_empty() {
            url.to_owned()
        } else {
            rendered.final_url
        },
        // ~keep Native-backend screenshot capture lives in the off-limits crawlberg-browser
        // ~keep crate and is out of scope here; `browser::browser_fetch` warns the caller
        // ~keep when `capture_screenshot` is set with this backend.
        screenshot: None,
    };
    Ok((response, refused, rendered.redirects, charset, result_cookies))
}

/// Content type assumed when the render reports none.
const DEFAULT_CONTENT_TYPE: &str = "text/html";

/// Status reported for a rendered page when the backend surfaces none.
const DEFAULT_RENDERED_STATUS: u16 = 200;

/// The proxy a render of `url` goes through, from [`crate::proxy::native_render_proxy`]. Its
/// credentials stay apart from its address; the native clients join them only to connect.
///
/// ~keep The render picks once: the page load and every request the page makes (module
/// ~keep imports, `fetch`, XHR) go through this one proxy.
pub(crate) fn native_proxy(config: &CrawlConfig, url: &str) -> Result<Option<UpstreamProxy>, CrawlError> {
    let host = url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    let Some(proxy) = crate::proxy::native_render_proxy(config, &host)? else {
        return Ok(None);
    };
    let (address, credentials) = proxy.into_parts();
    let credentials = credentials.map(|credentials| ProxyCredentials {
        username: credentials.username,
        password: credentials.password,
    });
    UpstreamProxy::new(address, credentials)
        .map(Some)
        .map_err(|e| CrawlError::invalid_config(e.to_string()))
}

/// Translate the crawl-level wait strategy into the native backend's own.
fn native_wait_until(wait: &BrowserWait) -> crawlberg_browser::adapter::NativeBrowserWait {
    match wait {
        BrowserWait::NetworkIdle => crawlberg_browser::adapter::NativeBrowserWait::NetworkIdle,
        BrowserWait::Selector => crawlberg_browser::adapter::NativeBrowserWait::Selector,
        BrowserWait::Fixed => crawlberg_browser::adapter::NativeBrowserWait::Load,
    }
}

/// Carry cookies from a previous fetch into the render.
///
/// `secure` and `http_only` are not tracked by [`CookieInfo`], so they are sent
/// as `false`; the render only needs name/value/domain/path to replay a session.
#[cfg(any(feature = "browser-chromiumoxide", test))]
fn to_native_cookies(prior_cookies: Option<&[CookieInfo]>) -> Vec<NBCookie> {
    prior_cookies
        .unwrap_or(&[])
        .iter()
        .map(|c| NBCookie {
            name: c.name.clone(),
            value: c.value.clone(),
            domain: c.domain.clone(),
            path: c.path.clone(),
            secure: false,
            http_only: false,
            host_only: false,
        })
        .collect()
}

/// Assemble the native backend's render configuration from the crawl config.
pub(crate) fn build_native_config(
    config: &CrawlConfig,
    url: &str,
    prior_cookies: Vec<NBCookie>,
    ssrf: std::sync::Arc<dyn crawlberg_browser::adapter::SsrfValidator>,
) -> Result<crawlberg_browser::adapter::NativeBrowserConfig, CrawlError> {
    Ok(crawlberg_browser::adapter::NativeBrowserConfig {
        user_agent: config.user_agent.clone(),
        timeout: config.browser.timeout,
        wait_until: native_wait_until(&config.browser.wait),
        extra_headers: std::collections::HashMap::new(),
        respect_robots_txt: config.respect_robots_txt,
        stealth: matches!(config.browser.mode, crate::types::BrowserMode::Stealth),
        proxy: native_proxy(config, url)?,
        prior_cookies,
        block_url_patterns: config.browser.block_url_patterns.clone(),
        eval_script: config.browser.eval_script.clone(),
        wait_selector: config.browser.wait_selector.clone(),
        robots_user_agent: config.browser.robots_user_agent.clone(),
        capture_network_events: config.browser.capture_network_events,
        ssrf: Some(ssrf),
        allow_file_access: false,
        origin_headers: crate::net::credentials::origin_headers(config),
        max_redirects: Some(config.max_redirects),
        // ~keep The same decision HTTP mode makes, so a page reads the same on both paths.
        document_decoder: Some(crate::html::decode_document),
        danger_accept_invalid_certs: config.danger_accept_invalid_certs,
    })
}

/// Project the response headers of one captured network event into [`ResponseMeta`].
fn response_meta_from_event(event: crawlberg_browser::adapter::NativeNetworkEvent) -> ResponseMeta {
    let headers = event.response_headers;
    ResponseMeta {
        server: headers.get("server").cloned(),
        etag: headers.get("etag").cloned(),
        last_modified: headers.get("last-modified").cloned(),
        cache_control: headers.get("cache-control").cloned(),
        x_powered_by: headers.get("x-powered-by").cloned(),
        content_language: headers.get("content-language").cloned(),
        content_encoding: headers.get("content-encoding").cloned(),
    }
}

fn cookie_info_from_native(cookie: NBCookie) -> CookieInfo {
    CookieInfo {
        name: cookie.name,
        value: cookie.value,
        domain: cookie.domain,
        path: cookie.path,
    }
}

/// Convert a [`StoredCookie`](crate::net::cookie::StoredCookie) from the HTTP cookie store
/// into a [`NativeStoredCookie`] for seeding [`NativeRenderState`].
pub(crate) fn stored_cookie_to_native(cookie: crate::net::cookie::StoredCookie) -> NativeStoredCookie {
    NativeStoredCookie {
        name: cookie.name,
        value: cookie.value,
        domain: cookie.domain,
        path: cookie.path,
        secure: cookie.secure,
        http_only: cookie.http_only,
        host_only: cookie.host_only,
        same_site: cookie.same_site,
        expires_unix_secs: cookie.expires_unix_secs.and_then(|ts| u64::try_from(ts).ok()),
        // ~keep The store does not record the origin; an unchanged cookie is never written back.
        secure_source: cookie.secure,
    }
}

/// Merge only the cookies changed by a native Auto render (new, modified, or deleted) back
/// into the engine's HTTP [`PolicyCookieStore`](crate::net::cookie::PolicyCookieStore),
/// scoped to the rendered page's hosts (`requested` and `final_url`).
///
/// Unchanged seeded cookies are left untouched so their original expiry and `SameSite`
/// attributes in the HTTP store are preserved, and so are a stored cookie `before` does not have
/// and one another request has written or deleted since the seed.
pub(crate) fn sync_native_cookie_delta(
    store: &crate::net::cookie::PolicyCookieStore,
    before: &[NativeStoredCookie],
    after: &[NativeStoredCookie],
    requested: &str,
    final_url: &str,
) {
    let hosts: Vec<String> = [requested, final_url]
        .into_iter()
        .filter_map(|raw| url::Url::parse(raw).ok())
        .filter_map(|url| url.host_str().map(str::to_ascii_lowercase))
        .collect();
    if hosts.is_empty() {
        return;
    }

    let identity = |cookie: &NativeStoredCookie| {
        (
            StoreSlot::new(&cookie.domain, &cookie.path, &cookie.name),
            cookie.host_only,
        )
    };
    // ~keep The native jar is in-process and starts empty, so what it held before the render is
    // ~keep exactly what it was seeded with.
    let merge = plan_cookie_merge(before, before, after, identity, |a, b| a == b);
    let seeded: std::collections::HashMap<StoreSlot, &str> = before
        .iter()
        .map(|cookie| (identity(cookie).0, cookie.value.as_str()))
        .collect();

    // ~keep Deletions go first: the store keys a host-only and a domain cookie by one domain
    // ~keep string, so a later deletion would expire the cookie that replaced the deleted one.
    let deletions = merge.deletions.into_iter().map(|cookie| (cookie, true));
    let upserts = merge.upserts.into_iter().map(|cookie| (cookie, false));
    let writes: Vec<CookieWrite> = deletions
        .chain(upserts)
        .filter(|(cookie, _)| native_cookie_in_hosts(cookie, &hosts))
        .filter_map(|(cookie, deleted)| {
            let mut write = native_cookie_write(cookie, deleted)?;
            write.expected = Some(vec![seeded.get(&write.slot).map(|value| (*value).to_owned())]);
            Some(write)
        })
        .collect();
    store.write_cookies(&writes);
}

fn native_cookie_in_hosts(cookie: &NativeStoredCookie, hosts: &[String]) -> bool {
    let domain = cookie.domain.trim_start_matches('.').to_ascii_lowercase();
    if domain.is_empty() {
        return false;
    }
    hosts.iter().any(|host| {
        host == &domain || (!cookie.host_only && host.strip_suffix(&domain).is_some_and(|prefix| prefix.ends_with('.')))
    })
}

/// The HTTP store write of `cookie`. It is admitted as a secure origin when the cookie is
/// `Secure`, when a secure origin set it, or when it is a deletion, which the renderer's jar has
/// already refused to an insecure origin that may not make it.
fn native_cookie_write(cookie: &NativeStoredCookie, deleted: bool) -> Option<CookieWrite> {
    let secure_origin = deleted || cookie.secure || cookie.secure_source;
    let domain = cookie.domain.trim_start_matches('.');
    if cookie.name.is_empty() || domain.is_empty() {
        return None;
    }
    let scheme = if secure_origin { "https" } else { "http" };
    let host = if domain.contains(':') && !domain.starts_with('[') {
        format!("[{domain}]")
    } else {
        domain.to_owned()
    };
    let mut url = url::Url::parse(&format!("{scheme}://cookie.invalid/")).ok()?;
    url.set_host(Some(&host)).ok()?;
    let path = if cookie.path.is_empty() {
        "/"
    } else {
        cookie.path.as_str()
    };
    let value = if deleted { "" } else { cookie.value.as_str() };
    let mut raw = format!("{}={value}; Path={path}", cookie.name);
    if !cookie.host_only {
        raw.push_str(&format!("; Domain=.{domain}"));
    }
    if cookie.secure {
        raw.push_str("; Secure");
    }
    if cookie.http_only {
        raw.push_str("; HttpOnly");
    }
    if !deleted && let Some(site) = &cookie.same_site {
        raw.push_str(&format!("; SameSite={site}"));
    }
    if deleted {
        raw.push_str("; Max-Age=0");
    } else if let Some(expiry) = cookie.expires_unix_secs {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        raw.push_str(&format!("; Max-Age={}", expiry.saturating_sub(now)));
    }
    Some(CookieWrite {
        slot: StoreSlot::new(domain, path, &cookie.name),
        url,
        header: reqwest::header::HeaderValue::from_str(&raw).ok()?,
        expected: None,
    })
}

/// ~keep Crawl navigation states start with an empty jar and retain it only across their own
/// redirect chain. Filter while host-only metadata still exists; public scrape extras stay intact.
fn native_result_cookies(
    cookies: &[NBCookie],
    requested: &str,
    final_url: &str,
    headers: &std::collections::HashMap<String, String>,
) -> Vec<CookieInfo> {
    let hosts: Vec<_> = [requested, final_url]
        .into_iter()
        .filter_map(|raw| url::Url::parse(raw).ok())
        .filter_map(|url| url.host_str().map(str::to_owned))
        .collect();
    let header_cookies = native_header_cookies(final_url, headers);
    let final_path = url::Url::parse(final_url).map_or_else(|_| "/".to_owned(), |url| url.path().to_owned());
    cookies
        .iter()
        .filter(|cookie| {
            !header_cookies
                .iter()
                .any(|header| native_header_matches(cookie, header, final_url))
        })
        .filter(|cookie| {
            cookie.domain.as_deref().is_some_and(|domain| {
                let domain = domain.trim_start_matches('.').to_ascii_lowercase();
                hosts.iter().any(|host| {
                    host == &domain
                        || (!cookie.host_only && host.strip_suffix(&domain).is_some_and(|prefix| prefix.ends_with('.')))
                })
            })
        })
        .cloned()
        .map(|cookie| {
            let host_only = cookie.host_only;
            let mut result = cookie_info_from_native(cookie);
            let host = result.domain.clone().unwrap_or_default();
            if host_only {
                result.domain = None;
            }
            result.with_stored_scope(host.trim_start_matches('.'), &final_path)
        })
        .collect()
}

fn native_header_cookies(final_url: &str, headers: &std::collections::HashMap<String, String>) -> Vec<CookieInfo> {
    let Ok(url) = url::Url::parse(final_url) else {
        return Vec::new();
    };
    let path = headers.get("set-cookie").and_then(|raw| {
        raw.split(';')
            .skip(1)
            .filter_map(|attribute| {
                let (name, value) = attribute.trim().split_once('=')?;
                name.trim().eq_ignore_ascii_case("path").then(|| value.trim())
            })
            .last()
            .filter(|value| value.starts_with('/'))
            .map(str::to_owned)
    });
    let headers = headers
        .iter()
        .map(|(name, value)| (name.clone(), vec![value.clone()]))
        .collect();
    let mut cookies = crate::http::extract_cookies_from_hashmap(&url, &headers);
    for cookie in &mut cookies {
        cookie.path = path.clone();
    }
    cookies
}

/// ~keep Existing header collection owns equivalent server cookies, including omitted Path
/// attributes. A rewrite stays the first observed header value, as the existing result dedup does.
fn native_header_matches(cookie: &NBCookie, header: &CookieInfo, final_url: &str) -> bool {
    let Ok(url) = url::Url::parse(final_url) else {
        return false;
    };
    let default_path = url
        .path()
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .filter(|path| !path.is_empty())
        .unwrap_or("/");
    let header_domain = header.domain.as_deref().or_else(|| url.host_str());
    cookie.name == header.name
        && cookie.host_only == header.domain.is_none()
        && cookie.domain.as_deref().map(|domain| domain.trim_start_matches('.'))
            == header_domain.map(|domain| domain.trim_start_matches('.'))
        && cookie.path.as_deref().unwrap_or("/") == header.path.as_deref().unwrap_or(default_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::types::AuthConfig;
    use crate::types::{BrowserConfig, ProxyConfig};

    fn native_public_header_config(
        receiver: &wiremock::MockServer,
        admitted: bool,
        listed: bool,
        seed: &str,
    ) -> CrawlConfig {
        let mut config = CrawlConfig::builder().allow_private_networks(true).build();
        config.respect_robots_txt = false;
        config.allow_subdomains = admitted;
        config.proxy = Some(ProxyConfig {
            url: receiver.uri(),
            username: None,
            password: None,
        });
        config.custom_headers.insert("X-Public".to_owned(), "public".to_owned());
        if listed {
            config.subdomain_header_allowlist.push("X-Public".to_owned());
        }
        let seed = url::Url::parse(seed).expect("seed URL must parse");
        config.credential_scope = crate::net::CredentialScope::for_seed(&seed, None);
        config
    }

    #[tokio::test]
    async fn reused_render_state_refreshes_public_header_authorization_from_each_config() {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let receiver = MockServer::start().await;
        Mock::given(wiremock::matchers::method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("<p>header policy</p>", "text/html"))
            .expect(4)
            .mount(&receiver)
            .await;
        let executor =
            NativeBrowserExecutor::new(crawlberg_browser::adapter::NativeBrowserExecutorConfig::with_workers(1))
                .expect("native executor must start");
        let mut state = NativeRenderState::new(&[]);
        let target = format!("http://sub.localhost:{}/", receiver.address().port());
        for (admitted, listed, seed) in [
            (true, true, "http://localhost/"),
            (false, true, "http://localhost/"),
            (true, false, "http://localhost/"),
            (true, true, "http://other.test/"),
        ] {
            let config = native_public_header_config(&receiver, admitted, listed, seed);
            native_browser_render(&target, &config, &mut state, &executor)
                .await
                .expect("render must succeed");
        }
        let requests = receiver
            .received_requests()
            .await
            .expect("receiver must record requests");
        assert_eq!(requests.len(), 4);
        let values: Vec<_> = requests
            .iter()
            .map(|request| {
                request
                    .headers
                    .get("x-public")
                    .map(|value| value.to_str().expect("public header is ASCII"))
            })
            .collect();
        assert_eq!(values, [Some("public"), None, None, None]);
    }

    /// The page every render in these tests is for.
    const PAGE: &str = "http://example.com/";

    fn proxy(url: &str, username: Option<&str>, password: Option<&str>) -> ProxyConfig {
        ProxyConfig {
            url: url.to_owned(),
            username: username.map(str::to_owned),
            password: password.map(str::to_owned),
        }
    }

    /// A config admitted for `http://example.com/`, carrying `auth`.
    fn admitted_config(auth: AuthConfig, custom_headers: std::collections::HashMap<String, String>) -> CrawlConfig {
        let seed = url::Url::parse("http://example.com/").expect("test URL must parse");
        CrawlConfig {
            custom_headers,
            auth: Some(auth),
            credential_scope: crate::net::CredentialScope::for_seed(&seed, None),
            ..CrawlConfig::default()
        }
    }

    fn test_validator(config: &CrawlConfig) -> std::sync::Arc<dyn crawlberg_browser::adapter::SsrfValidator> {
        crate::net::browser_policy::recording_validator_for(&config.ssrf).0
    }

    #[test]
    fn should_not_claim_domain_cookie_as_equivalent_to_host_only_header_cookie() {
        let cookie = |host_only| NBCookie {
            name: "result".into(),
            value: "1".into(),
            domain: Some("example.com".into()),
            path: Some("/".into()),
            secure: false,
            http_only: false,
            host_only,
        };
        let headers = std::collections::HashMap::from([("set-cookie".into(), "result=1; Path=/".into())]);
        let result = native_result_cookies(
            &[cookie(true), cookie(false)],
            "https://example.com/",
            "https://example.com/",
            &headers,
        );
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "result");
        assert_eq!(result[0].domain.as_deref(), Some(".example.com"));
    }

    #[test]
    fn should_preserve_case_sensitive_path_for_native_header_ownership() {
        let headers = std::collections::HashMap::from([(
            "set-cookie".into(),
            "result=1; Expires=Thu, 01 Jan 2037 00:00:00 GMT; pAtH=/Folder".into(),
        )]);
        let cookies = native_header_cookies("https://example.com/", &headers);
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].path.as_deref(), Some("/Folder"));
    }

    #[test]
    fn should_use_the_default_path_when_the_last_path_attribute_is_invalid() {
        let headers =
            std::collections::HashMap::from([("set-cookie".into(), "result=1; Path=/Folder; Path=relative".into())]);
        let cookies = native_header_cookies("https://example.com/a/b/c", &headers);
        assert_eq!(cookies.len(), 1);
        assert_eq!(
            cookies[0].path, None,
            "the later relative Path replaces /Folder with the default path"
        );
    }

    #[test]
    fn should_leave_header_equivalent_native_cookies_to_header_collection() {
        let cookie = |name: &str, value: &str| NBCookie {
            name: name.into(),
            value: value.into(),
            domain: Some("example.com".into()),
            path: Some("/folder".into()),
            secure: false,
            http_only: false,
            host_only: true,
        };
        let headers = std::collections::HashMap::from([("set-cookie".into(), "result=1".into())]);
        let cookies = vec![cookie("result", "rewritten"), cookie("script", "2")];
        let result = native_result_cookies(
            &cookies,
            "https://example.com/folder/page",
            "https://example.com/folder/page",
            &headers,
        );
        assert_eq!(result.len(), 1);
        assert_eq!(
            (&result[0].name, &result[0].value),
            (&"script".to_owned(), &"2".to_owned())
        );
        assert_eq!(result[0].domain.as_deref(), Some("example.com"));
    }

    #[test]
    fn should_filter_native_cookie_domains_before_losing_host_only_metadata() {
        let cookie = |name: &str, domain: Option<&str>, host_only| NBCookie {
            name: name.into(),
            value: "value".into(),
            domain: domain.map(str::to_owned),
            path: Some("/".into()),
            secure: false,
            http_only: false,
            host_only,
        };
        let cookies = vec![
            cookie("parent", Some("example.com"), false),
            cookie("host_only", Some("example.com"), true),
            cookie("suffix", Some("ample.com"), false),
            cookie("foreign", Some("other.test"), false),
            cookie("unspecified", None, false),
            cookie("final", Some("final.test"), true),
        ];
        let delta = native_result_cookies(
            &cookies,
            "https://sub.example.com/",
            "https://final.test/",
            &Default::default(),
        );
        let names: Vec<_> = delta.iter().map(|cookie| cookie.name.as_str()).collect();
        assert_eq!(names, vec!["parent", "final"]);
    }

    #[test]
    fn a_bearer_token_and_the_custom_headers_are_scoped_to_the_seed_host() {
        let custom_headers = std::collections::HashMap::from([("x-custom".to_owned(), "value".to_owned())]);
        let config = admitted_config(
            AuthConfig::Bearer {
                token: "secret-token".to_owned(),
            },
            custom_headers,
        );

        let native = build_native_config(&config, PAGE, Vec::new(), test_validator(&config))
            .expect("an admitted config must build");

        assert!(
            native.extra_headers.is_empty(),
            "every host receives extra_headers, so nothing may be there: {:?}",
            native.extra_headers
        );
        let scoped = native
            .origin_headers
            .expect("the headers must be scoped to the seed host");
        assert_eq!(scoped.host, "example.com");
        assert_eq!(
            scoped.headers,
            [
                ("x-custom".to_owned(), "value".to_owned()),
                ("Authorization".to_owned(), "Bearer secret-token".to_owned()),
            ]
        );
    }

    #[test]
    fn an_explicit_auth_header_keeps_its_name() {
        let config = admitted_config(
            AuthConfig::Header {
                name: "X-Api-Key".to_owned(),
                value: "k".to_owned(),
            },
            std::collections::HashMap::new(),
        );

        let scoped = build_native_config(&config, PAGE, Vec::new(), test_validator(&config))
            .expect("an admitted config must build")
            .origin_headers
            .expect("the header must be scoped to the seed host");
        assert_eq!(scoped.headers, [("X-Api-Key".to_owned(), "k".to_owned())]);
    }

    #[test]
    fn no_scoped_headers_when_there_is_nothing_to_send() {
        let seed = url::Url::parse("http://example.com/").expect("test URL must parse");
        let config = CrawlConfig {
            credential_scope: crate::net::CredentialScope::for_seed(&seed, None),
            ..CrawlConfig::default()
        };

        let native = build_native_config(&config, PAGE, Vec::new(), test_validator(&config))
            .expect("an admitted config must build");
        assert_eq!(native.origin_headers, None);
    }

    /// The address and the credentials `config` renders through.
    fn resolved(config: &CrawlConfig) -> Option<(String, Option<(String, String)>)> {
        native_proxy(config, PAGE)
            .expect("the proxy must resolve")
            .map(|proxy| {
                let credentials = proxy
                    .credentials()
                    .map(|credentials| (credentials.username.clone(), credentials.password.clone()));
                (proxy.address().to_string(), credentials)
            })
    }

    fn credentials(user: &str, password: &str) -> Option<(String, String)> {
        Some((user.to_owned(), password.to_owned()))
    }

    #[test]
    fn proxy_credentials_stay_out_of_http_and_https_addresses() {
        for (url, address) in [
            ("http://proxy:8080", "http://proxy:8080/"),
            ("https://proxy:8443", "https://proxy:8443/"),
        ] {
            let config = CrawlConfig {
                proxy: Some(proxy(url, Some("u"), Some("p"))),
                ..CrawlConfig::default()
            };
            assert_eq!(resolved(&config), Some((address.to_owned(), credentials("u", "p"))));
        }
    }

    #[test]
    fn an_uppercase_proxy_scheme_keeps_separate_credentials() {
        let config = CrawlConfig {
            proxy: Some(proxy("HTTP://proxy.test:8080", Some("alice"), Some("s3cr3t"))),
            ..CrawlConfig::default()
        };
        let native = build_native_config(&config, PAGE, Vec::new(), test_validator(&config))
            .expect("the native config must build");
        let proxy = native.proxy.expect("the native config must carry the proxy");

        assert_eq!(proxy.address().as_str(), "http://proxy.test:8080/");
        assert_eq!(
            proxy
                .credentials()
                .map(|credentials| (credentials.username.as_str(), credentials.password.as_str())),
            Some(("alice", "s3cr3t"))
        );
    }

    #[test]
    fn an_uppercase_proxy_scheme_decodes_and_redacts_url_credentials() {
        let encoded_password = "p%40ss%3Aw%2Ford";
        let decoded_password = "p@ss:w/ord";
        let config = CrawlConfig {
            proxy: Some(proxy(
                &format!("HTTP://alice:{encoded_password}@proxy.test:8080"),
                None,
                None,
            )),
            ..CrawlConfig::default()
        };
        let native = build_native_config(&config, PAGE, Vec::new(), test_validator(&config))
            .expect("the native config must build");
        let native_debug = format!("{native:?}");
        let proxy = native.proxy.expect("the native config must carry the proxy");
        let proxy_debug = format!("{proxy:?}");

        assert_eq!(proxy.address().as_str(), "http://proxy.test:8080/");
        assert_eq!(
            proxy
                .credentials()
                .map(|credentials| (credentials.username.as_str(), credentials.password.as_str())),
            Some(("alice", decoded_password))
        );
        for (surface, debug) in [("native config", native_debug), ("upstream proxy", proxy_debug)] {
            assert!(
                !debug.contains(encoded_password),
                "{surface} debug leaked the encoded password: {debug}"
            );
            assert!(
                !debug.contains(decoded_password),
                "{surface} debug leaked the decoded password: {debug}"
            );
        }
    }

    #[test]
    fn a_credential_free_proxy_is_returned_as_parsed() {
        let plain = CrawlConfig {
            proxy: Some(proxy("http://proxy:8080", None, None)),
            ..CrawlConfig::default()
        };
        assert_eq!(resolved(&plain), Some(("http://proxy:8080/".to_owned(), None)));
        assert_eq!(resolved(&CrawlConfig::default()), None);
    }

    #[test]
    fn an_unparseable_proxy_is_a_config_error() {
        let config = CrawlConfig {
            proxy: Some(proxy("not a url", Some("alice"), Some("s3cr3t"))),
            ..CrawlConfig::default()
        };
        assert!(
            matches!(native_proxy(&config, PAGE), Err(CrawlError::InvalidConfig { .. })),
            "a malformed proxy address must be a config error"
        );
    }

    #[test]
    fn a_socks_proxy_is_refused_for_the_native_backend() {
        let socks = CrawlConfig {
            proxy: Some(proxy("socks5://proxy:1080", Some("u"), Some("p"))),
            ..CrawlConfig::default()
        };
        let err = native_proxy(&socks, PAGE).expect_err("the native clients cannot speak SOCKS");
        assert!(err.to_string().contains("'socks5'"), "{err}");
    }

    #[test]
    fn a_password_with_special_characters_keeps_its_value_and_the_host() {
        // ~keep A `:`/`@`/`/` in a credential must not be able to end the userinfo early and
        // ~keep smuggle in a different host.
        let config = CrawlConfig {
            proxy: Some(proxy(
                "http://proxy.test:8080",
                Some("weird:user@name"),
                Some("p@ss:w/ord"),
            )),
            ..CrawlConfig::default()
        };
        assert_eq!(
            resolved(&config),
            Some((
                "http://proxy.test:8080/".to_owned(),
                credentials("weird:user@name", "p@ss:w/ord")
            ))
        );
    }

    #[test]
    fn the_browser_proxy_overrides_the_crawl_wide_proxy() {
        let config = CrawlConfig {
            proxy: Some(proxy("http://crawl-proxy:1", None, None)),
            browser: BrowserConfig {
                proxy: Some(proxy("http://browser-proxy:2", None, None)),
                ..BrowserConfig::default()
            },
            ..CrawlConfig::default()
        };
        assert_eq!(resolved(&config), Some(("http://browser-proxy:2/".to_owned(), None)));
    }

    /// A provider that hands out `proxy` (or none) and records the hosts it is asked for.
    #[derive(Debug)]
    struct Provider {
        proxy: Option<ProxyConfig>,
        hosts: std::sync::Mutex<Vec<String>>,
    }

    impl crate::ProxyProvider for Provider {
        fn next_proxy(&self, host: &str) -> Option<ProxyConfig> {
            self.hosts.lock().expect("hosts lock").push(host.to_owned());
            self.proxy.clone()
        }
    }

    fn with_provider(config: CrawlConfig, proxy: Option<ProxyConfig>) -> (CrawlConfig, std::sync::Arc<Provider>) {
        let provider = std::sync::Arc::new(Provider {
            proxy,
            hosts: std::sync::Mutex::new(Vec::new()),
        });
        let config = CrawlConfig {
            proxy_provider: Some(provider.clone()),
            ..config
        };
        (config, provider)
    }

    #[test]
    fn a_render_goes_through_the_proxy_the_provider_picks_for_the_page_host() {
        let crawl_wide = CrawlConfig {
            proxy: Some(proxy("http://crawl-proxy:1", None, None)),
            ..CrawlConfig::default()
        };
        let (config, provider) = with_provider(crawl_wide, Some(proxy("http://picked:3", Some("u"), Some("p"))));
        assert_eq!(
            resolved(&config),
            Some(("http://picked:3/".to_owned(), credentials("u", "p")))
        );
        assert_eq!(*provider.hosts.lock().expect("hosts lock"), ["example.com"]);
    }

    #[test]
    fn a_render_goes_direct_when_the_provider_picks_no_proxy() {
        let crawl_wide = CrawlConfig {
            proxy: Some(proxy("http://crawl-proxy:1", None, None)),
            ..CrawlConfig::default()
        };
        let (config, _) = with_provider(crawl_wide, None);
        assert_eq!(resolved(&config), None);
    }

    #[test]
    fn a_render_refuses_an_invalid_proxy_from_the_provider() {
        let (config, _) = with_provider(
            CrawlConfig::default(),
            Some(proxy("http://operator:4242#tail@proxy:1", None, None)),
        );
        let error =
            native_proxy(&config, PAGE).expect_err("an invalid provider proxy must fail instead of sending direct");
        assert!(error.to_string().contains("percent-encode"), "{error}");
    }

    #[test]
    fn the_browser_proxy_wins_over_the_provider() {
        let browser = CrawlConfig {
            browser: BrowserConfig {
                proxy: Some(proxy("http://browser-proxy:2", None, None)),
                ..BrowserConfig::default()
            },
            ..CrawlConfig::default()
        };
        let (config, provider) = with_provider(browser, Some(proxy("http://picked:3", None, None)));
        assert_eq!(resolved(&config), Some(("http://browser-proxy:2/".to_owned(), None)));
        assert!(
            provider.hosts.lock().expect("hosts lock").is_empty(),
            "the provider is not asked"
        );
    }

    #[test]
    fn a_socks_proxy_from_the_provider_fails_the_render() {
        let (config, _) = with_provider(CrawlConfig::default(), Some(proxy("socks5://picked:1080", None, None)));
        let err = native_proxy(&config, PAGE).expect_err("the native clients cannot speak SOCKS");
        assert!(err.to_string().contains("'socks5'"), "{err}");
    }

    #[test]
    fn a_fixed_wait_maps_to_the_native_load_strategy() {
        assert!(matches!(
            native_wait_until(&BrowserWait::Fixed),
            crawlberg_browser::adapter::NativeBrowserWait::Load
        ));
        assert!(matches!(
            native_wait_until(&BrowserWait::NetworkIdle),
            crawlberg_browser::adapter::NativeBrowserWait::NetworkIdle
        ));
        assert!(matches!(
            native_wait_until(&BrowserWait::Selector),
            crawlberg_browser::adapter::NativeBrowserWait::Selector
        ));
    }

    #[test]
    fn prior_cookies_are_forwarded_with_name_value_domain_and_path() {
        let cookies = vec![CookieInfo {
            name: "sid".to_owned(),
            value: "abc".to_owned(),
            domain: Some("example.com".to_owned()),
            path: Some("/".to_owned()),
        }];

        let native = to_native_cookies(Some(&cookies));

        assert_eq!(native.len(), 1);
        assert_eq!(native[0].name, "sid");
        assert_eq!(native[0].value, "abc");
        assert_eq!(native[0].domain.as_deref(), Some("example.com"));
        assert_eq!(native[0].path.as_deref(), Some("/"));
        assert!(to_native_cookies(None).is_empty(), "no prior cookies means none sent");
    }

    #[test]
    fn a_network_event_projects_only_the_documented_response_headers() {
        let mut response_headers = std::collections::HashMap::new();
        response_headers.insert("server".to_owned(), "nginx".to_owned());
        response_headers.insert("etag".to_owned(), "\"abc\"".to_owned());
        response_headers.insert("x-ignored".to_owned(), "nope".to_owned());

        let meta = response_meta_from_event(crawlberg_browser::adapter::NativeNetworkEvent {
            url: "https://example.com/".to_owned(),
            method: "GET".to_owned(),
            resource_type: "document".to_owned(),
            status: 200,
            request_headers: std::collections::HashMap::new(),
            response_headers,
            body_size: 0,
            timestamp_ms: 0,
        });

        assert_eq!(meta.server.as_deref(), Some("nginx"));
        assert_eq!(meta.etag.as_deref(), Some("\"abc\""));
        assert_eq!(meta.last_modified, None);
        assert_eq!(meta.cache_control, None);
    }

    #[tokio::test]
    async fn a_native_fetch_carries_rendered_headers_onto_the_http_response() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let site = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw("<html><body>page</body></html>", "text/html")
                    .append_header("etag", "\"native-v1\"")
                    .append_header("x-robots-tag", "noindex"),
            )
            .mount(&site)
            .await;
        let executor =
            NativeBrowserExecutor::new(crawlberg_browser::adapter::NativeBrowserExecutorConfig::with_workers(1))
                .expect("a single-worker executor must start");
        let config = CrawlConfig {
            browser: BrowserConfig {
                backend: crate::types::BrowserBackend::Native,
                mode: crate::types::BrowserMode::Always,
                timeout: Duration::from_secs(10),
                ..BrowserConfig::default()
            },
            ..CrawlConfig::builder().allow_private_networks(true).build()
        };

        let (response, _, _, _) = native_browser_fetch(&site.uri(), &config, None, &executor)
            .await
            .expect("the native render must succeed");

        assert!(
            !response.headers.is_empty(),
            "the native conversion must retain headers"
        );
        let etag = response.headers.get("etag").expect("the rendered ETag must survive");
        assert_eq!(etag.as_slice(), ["\"native-v1\""]);
        let robots = response
            .headers
            .get("x-robots-tag")
            .expect("the rendered X-Robots-Tag must survive");
        assert_eq!(robots.as_slice(), ["noindex"]);
    }

    /// Render `http://<host>:<port>/` with one prior cookie for `domain`; return the Cookie
    /// headers the page request carried.
    async fn cookies_sent_with_a_prior_cookie(host: &str, domain: &str) -> Vec<String> {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let site = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("<html><body>page</body></html>", "text/html"))
            .mount(&site)
            .await;
        let executor =
            NativeBrowserExecutor::new(crawlberg_browser::adapter::NativeBrowserExecutorConfig::with_workers(1))
                .expect("a single-worker executor must start");
        let config = CrawlConfig {
            browser: BrowserConfig {
                backend: crate::types::BrowserBackend::Native,
                mode: crate::types::BrowserMode::Always,
                timeout: Duration::from_secs(10),
                ..BrowserConfig::default()
            },
            ..CrawlConfig::builder().allow_private_networks(true).build()
        };
        let prior = [CookieInfo {
            name: "session".to_owned(),
            value: "abc".to_owned(),
            domain: Some(domain.to_owned()),
            path: Some("/".to_owned()),
        }];

        let url = format!("http://{host}:{}/", site.address().port());
        native_browser_fetch(&url, &config, Some(&prior), &executor)
            .await
            .expect("the render must succeed");

        let requests = site.received_requests().await.expect("request recording is on");
        requests
            .iter()
            .flat_map(|r| r.headers.get_all("cookie").iter())
            .filter_map(|v| v.to_str().ok().map(str::to_owned))
            .collect()
    }

    /// The caller's prior cookies start the render's jar: the page request carries them.
    #[tokio::test]
    async fn a_native_fetch_sends_the_prior_cookies_it_is_given() {
        let sent = cookies_sent_with_a_prior_cookie("127.0.0.1", "127.0.0.1").await;
        assert_eq!(sent, ["session=abc"], "the page request must carry the prior cookie");
    }

    /// A prior cookie names its domain, so it also goes to that domain's subdomains.
    #[tokio::test]
    async fn a_native_fetch_sends_a_prior_cookie_to_a_subdomain_of_its_domain() {
        let sent = cookies_sent_with_a_prior_cookie("a.localhost", "localhost").await;
        assert_eq!(
            sent,
            ["session=abc"],
            "a.localhost must get the prior cookie for localhost"
        );
    }

    #[test]
    fn sync_native_cookie_delta_keeps_a_cookie_that_moves_between_host_only_and_domain_scope() {
        let cookie = |host_only: bool, value: &str| NativeStoredCookie {
            name: "sid".to_owned(),
            value: value.to_owned(),
            domain: "app.example.org".to_owned(),
            path: "/".to_owned(),
            secure: false,
            http_only: false,
            host_only,
            same_site: None,
            expires_unix_secs: None,
            secure_source: false,
        };
        let url = "https://app.example.org/";
        for was_host_only in [true, false] {
            let store = crate::net::cookie::PolicyCookieStore::default();
            let old = cookie(was_host_only, "old");
            write_native_cookie_to_store(&store, &old);

            sync_native_cookie_delta(&store, &[old], &[cookie(!was_host_only, "new")], url, url);

            let stored = store.unexpired_cookies();
            assert_eq!(stored.len(), 1, "was_host_only={was_host_only}: {stored:?}");
            assert_eq!(stored[0].value, "new");
            assert_eq!(stored[0].host_only, !was_host_only);
        }
    }

    #[test]
    fn sync_native_cookie_delta_leaves_stored_slots_it_was_not_seeded_with() {
        let cookie = |name: &str, path: &str, host_only: bool, value: &str| NativeStoredCookie {
            name: name.to_owned(),
            value: value.to_owned(),
            domain: "app.example.org".to_owned(),
            path: path.to_owned(),
            secure: false,
            http_only: host_only,
            host_only,
            same_site: None,
            expires_unix_secs: None,
            secure_source: false,
        };
        let store = crate::net::cookie::PolicyCookieStore::default();
        let seeded = cookie("sid", "/", true, "server");
        write_native_cookie_to_store(&store, &seeded);
        write_native_cookie_to_store(&store, &cookie("late", "/", true, "stored"));
        let url = "https://app.example.org/";

        let after = [
            seeded.clone(),
            cookie("sid", "/", false, "shadow"),
            cookie("late", "/", false, "page"),
        ];
        sync_native_cookie_delta(&store, &[seeded], &after, url, url);

        let mut stored: Vec<_> = store
            .unexpired_cookies()
            .into_iter()
            .map(|c| (c.name, c.value, c.host_only))
            .collect();
        stored.sort();
        assert_eq!(
            stored,
            [
                ("late".to_owned(), "stored".to_owned(), true),
                ("sid".to_owned(), "server".to_owned(), true),
            ]
        );
    }

    #[test]
    fn sync_native_cookie_delta_merges_only_changed_and_deleted_in_scope_cookies() {
        use reqwest::cookie::CookieStore as _;

        let store = crate::net::cookie::PolicyCookieStore::default();
        let origin = url::Url::parse("https://app.example.org/app").expect("origin URL");
        for raw in [
            "unchanged=keep; Path=/app; Secure; HttpOnly; SameSite=Strict; Max-Age=7200",
            "session=old; Path=/app; HttpOnly; Max-Age=3600",
            "deleted=bye; Path=/app; Secure",
        ] {
            let header = reqwest::header::HeaderValue::from_str(raw).expect("cookie header");
            store.set_cookies(&mut std::iter::once(&header), &origin);
        }

        let original_unchanged = store
            .unexpired_cookies()
            .into_iter()
            .find(|c| c.name == "unchanged")
            .expect("unchanged cookie must be present");

        let before: Vec<NativeStoredCookie> = store
            .unexpired_cookies()
            .into_iter()
            .map(stored_cookie_to_native)
            .collect();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_secs();

        let unchanged_after = before
            .iter()
            .find(|c| c.name == "unchanged")
            .expect("unchanged cookie in before")
            .clone();
        let after = vec![
            unchanged_after,
            NativeStoredCookie {
                name: "session".to_owned(),
                value: "new".to_owned(),
                domain: "app.example.org".to_owned(),
                path: "/app".to_owned(),
                secure: false,
                http_only: true,
                host_only: true,
                same_site: Some("Lax".to_owned()),
                expires_unix_secs: Some(now + 1800),
                secure_source: false,
            },
            NativeStoredCookie {
                name: "added".to_owned(),
                value: "fresh".to_owned(),
                domain: "app.example.org".to_owned(),
                path: "/".to_owned(),
                secure: false,
                http_only: true,
                host_only: true,
                same_site: None,
                expires_unix_secs: None,
                secure_source: false,
            },
            NativeStoredCookie {
                name: "parent".to_owned(),
                value: "wide".to_owned(),
                domain: "example.org".to_owned(),
                path: "/".to_owned(),
                secure: false,
                http_only: false,
                host_only: false,
                same_site: None,
                expires_unix_secs: None,
                secure_source: false,
            },
            NativeStoredCookie {
                name: "parent_host_only".to_owned(),
                value: "excluded".to_owned(),
                domain: "example.org".to_owned(),
                path: "/".to_owned(),
                secure: false,
                http_only: false,
                host_only: true,
                same_site: None,
                expires_unix_secs: None,
                secure_source: false,
            },
            NativeStoredCookie {
                name: "foreign".to_owned(),
                value: "tracker".to_owned(),
                domain: "tracker.test".to_owned(),
                path: "/".to_owned(),
                secure: false,
                http_only: false,
                host_only: true,
                same_site: None,
                expires_unix_secs: None,
                secure_source: false,
            },
        ];

        sync_native_cookie_delta(
            &store,
            &before,
            &after,
            "https://app.example.org/app",
            "https://app.example.org/app",
        );

        let stored: std::collections::HashMap<String, crate::net::cookie::StoredCookie> = store
            .unexpired_cookies()
            .into_iter()
            .map(|c| (c.name.clone(), c))
            .collect();
        assert_eq!(
            stored.get("unchanged"),
            Some(&original_unchanged),
            "unchanged cookie must retain its exact original expiry and SameSite"
        );
        let session = stored.get("session").expect("rotated session must be stored");
        assert_eq!(session.value, "new");
        assert!(session.http_only);
        assert_eq!(session.same_site.as_deref(), Some("Lax"));
        assert!(session.expires_unix_secs.is_some_and(|exp| exp > now as i64));
        assert_eq!(stored.get("added").map(|c| c.value.as_str()), Some("fresh"));
        let parent = stored.get("parent").expect("parent domain cookie must be stored");
        assert_eq!(parent.value, "wide");
        assert!(!parent.host_only);
        assert!(!stored.contains_key("deleted"), "deleted cookie must be removed");
        assert!(!stored.contains_key("foreign"), "foreign-host cookie must be ignored");
        assert!(
            !stored.contains_key("parent_host_only"),
            "host-only cookie of another host must be ignored"
        );
    }

    fn write_native_cookie_to_store(store: &crate::net::cookie::PolicyCookieStore, cookie: &NativeStoredCookie) {
        store.write_cookies(&Vec::from_iter(native_cookie_write(cookie, false)));
    }

    fn sid(path: &str, value: &str, secure: bool, secure_source: bool) -> NativeStoredCookie {
        NativeStoredCookie {
            name: "sid".to_owned(),
            value: value.to_owned(),
            domain: "app.example.org".to_owned(),
            path: path.to_owned(),
            secure,
            http_only: false,
            host_only: true,
            same_site: None,
            expires_unix_secs: None,
            secure_source,
        }
    }

    fn stored_values(store: &crate::net::cookie::PolicyCookieStore) -> Vec<String> {
        let mut values: Vec<_> = store.unexpired_cookies().into_iter().map(|c| c.value).collect();
        values.sort();
        values
    }

    #[test]
    fn sync_native_cookie_delta_copies_a_shadowing_cookie_only_from_a_secure_origin() {
        let url = "https://app.example.org/app";
        for (secure_source, expected) in [(true, vec!["child", "parent"]), (false, vec!["parent"])] {
            let store = crate::net::cookie::PolicyCookieStore::default();
            let parent = sid("/", "parent", true, true);
            write_native_cookie_to_store(&store, &parent);

            let after = [parent.clone(), sid("/app", "child", false, secure_source)];
            sync_native_cookie_delta(&store, &[parent], &after, url, url);

            assert_eq!(stored_values(&store), expected, "secure_source={secure_source}");
        }
    }

    #[test]
    fn sync_native_cookie_delta_leaves_a_slot_that_changed_since_the_seed() {
        use reqwest::cookie::CookieStore as _;
        let url = "https://app.example.org/";
        let origin = url::Url::parse(url).expect("origin URL");
        let seed = [sid("/", "1", false, false)];
        let changed = [sid("/", "2", false, true)];
        for (concurrent, after, expected) in [
            ("sid=; Path=/; Max-Age=0", &changed[..], Vec::<&str>::new()),
            ("sid=newer; Path=/", &changed[..], vec!["newer"]),
            ("sid=newer; Path=/", &[][..], vec!["newer"]),
        ] {
            let store = crate::net::cookie::PolicyCookieStore::default();
            write_native_cookie_to_store(&store, &seed[0]);
            let header = reqwest::header::HeaderValue::from_static(concurrent);
            store.set_cookies(&mut std::iter::once(&header), &origin);

            sync_native_cookie_delta(&store, &seed, after, url, url);

            assert_eq!(stored_values(&store), expected, "{concurrent}");
        }
    }
}
