//! Navigate a pre-existing CDP page, wait for rendering, and extract the final
//! HTML (plus an optional screenshot). This is the per-page work shared by both
//! the pooled and one-shot chromiumoxide fetch paths in the parent module.

use std::collections::HashMap;
use std::time::Duration;

use chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams;
use chromiumoxide::cdp::browser_protocol::page::CaptureScreenshotFormat;
use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;
use chromiumoxide::page::ScreenshotParams;

use super::BrowserPage;
use super::cookies::{apply_prior_cookies, page_cookies, result_cookie_delta};
use super::launch::resolve_default_user_agent;
use crate::chrome_frame::{
    committed_document, document_charset, error_page_error, page_content, read_one_document_within, wait_for_selector,
};
use crate::error::CrawlError;
use crate::http::HttpResponse;
use crate::ssrf_intercept::{DocumentResponse, StoppedResponse, Watch};
use crate::tower::BodyText;
use crate::types::{BrowserCookie, BrowserWait, CrawlConfig};

/// Viewport a stealth session presents, chosen to match a common desktop display
/// so the reported metrics are unremarkable.
const STEALTH_VIEWPORT_WIDTH: u32 = 1920;
const STEALTH_VIEWPORT_HEIGHT: u32 = 1080;

/// Status reported for a CDP-rendered page when no main-frame response was intercepted,
/// and the content type reported for every rendered page.
const RENDERED_PAGE_STATUS: u16 = 200;
const RENDERED_PAGE_CONTENT_TYPE: &str = "text/html";

/// How often the quiescence wait looks for a response the navigation stopped on.
const DOM_QUIET_STOP_POLL: Duration = Duration::from_millis(25);

/// How long past its cap the quiescence script may take to answer.
const DOM_QUIET_ANSWER_MARGIN: Duration = Duration::from_secs(1);

/// The settle delay used when the quiescence script cannot run.
const DOM_QUIET_FALLBACK: Duration = Duration::from_millis(500);

/// How long the read of a page that hit `browser.timeout` may take.
const PARTIAL_READ_BUDGET: Duration = Duration::from_secs(5);

/// What a read of a partial page leaves of the overall deadline for the fetch to return its result.
const PARTIAL_READ_DEADLINE_MARGIN: Duration = Duration::from_millis(250);

/// How long a page screenshot may take before the page is reported without one.
const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(5);

// ~keep The generated CDP schema exposes newer URLPattern syntax only; the browser config
// ~keep promises the legacy '*' glob syntax, which Chrome's deprecated `urls` field accepts.
#[derive(serde::Serialize)]
struct BlockedUrls {
    urls: Vec<String>,
}

impl chromiumoxide::Method for BlockedUrls {
    fn identifier(&self) -> chromiumoxide::types::MethodId {
        "Network.setBlockedURLs".into()
    }
}

impl chromiumoxide::Command for BlockedUrls {
    type Response = chromiumoxide::cdp::browser_protocol::network::SetBlockedUrLsReturns;
}

/// The command that sets the blocked URL patterns of a page, or `None` when the list is empty.
///
/// ~keep A page starts with no blocked pattern, and a page kept for another fetch gets its
/// ~keep patterns cleared first (`clear_blocked_urls`). So an empty list needs no command, and a
/// ~keep command that is not sent cannot fail the fetch.
fn blocked_urls_command(patterns: &[String]) -> Option<BlockedUrls> {
    (!patterns.is_empty()).then(|| BlockedUrls {
        urls: patterns.to_vec(),
    })
}

/// Clear the blocked URL patterns that the fetch with `config` set on `page`, before the page is
/// kept for another fetch. Returns `false` when the page still has them: such a page is not kept.
///
/// ~keep The next fetch on the page can have other patterns, or none. A fetch with no pattern
/// ~keep sends no command, so the patterns must not outlive the fetch that set them.
pub(super) async fn clear_blocked_urls(page: &chromiumoxide::Page, config: &CrawlConfig) -> bool {
    if config.browser.block_url_patterns.is_empty() {
        return true;
    }
    let cleared = tokio::time::timeout(
        config.browser.shutdown_timeout,
        page.execute(BlockedUrls { urls: Vec::new() }),
    )
    .await;
    matches!(cleared, Ok(Ok(_)))
}

/// Navigate a pre-existing CDP page to `url`, wait for rendering, and extract
/// the final HTML. The caller provides the page; this function does not
/// create or close it.
///
/// `watch` is the SSRF check on the page's browser. The caller keeps it until the page is
/// closed or parked, so the requests the page sends during the extra wait, while it is read,
/// and while it is screenshotted are checked too.
///
/// Chrome follows at most `config.max_redirects` redirects: HTTP redirects, and the navigations
/// the page starts (a meta refresh or a script) count one each. A chain of HTTP redirects longer
/// than that ends on the redirect response at the limit, the way the HTTP fetch path ends. A
/// navigation the page starts past the limit is dropped, and the page keeps its document. A
/// response Chrome does not commit (204, 205, 304) ends the fetch on that response.
///
/// Setup, navigation and rendering use the deadline shared by every attempt of this fetch.
/// The caller waits for the domain turn before acquiring the page.
pub(super) async fn page_fetch(
    url: &str,
    config: &CrawlConfig,
    page: &chromiumoxide::Page,
    watch: &Watch,
    prior_cookies: Option<&[BrowserCookie]>,
    want_screenshot: bool,
    deadline: tokio::time::Instant,
) -> Result<BrowserPage, CrawlError> {
    tokio::time::timeout_at(
        deadline,
        fetch_in_turn(url, config, page, watch, prior_cookies, want_screenshot, deadline),
    )
    .await
    .unwrap_or_else(|_| Err(super::overall_deadline_error(config.browser.overall_timeout)))
}

/// Set `page` up and read `url` from it, in the turn of its domain.
async fn fetch_in_turn(
    url: &str,
    config: &CrawlConfig,
    page: &chromiumoxide::Page,
    watch: &Watch,
    prior_cookies: Option<&[BrowserCookie]>,
    want_screenshot: bool,
    deadline: tokio::time::Instant,
) -> Result<BrowserPage, CrawlError> {
    let stealth = matches!(config.browser.mode, crate::types::BrowserMode::Stealth);

    if stealth {
        crate::stealth::apply_stealth_patches(page).await;
    }

    apply_user_agent(page, config, stealth).await?;
    if let Some(command) = blocked_urls_command(&config.browser.block_url_patterns) {
        page.execute(command)
            .await
            .map_err(|error| CrawlError::browser_error(format!("failed to set blocked URL patterns: {error}")))?;
    }

    if stealth && let Err(e) = set_viewport(page, STEALTH_VIEWPORT_WIDTH, STEALTH_VIEWPORT_HEIGHT).await {
        return Err(CrawlError::browser_error(format!("failed to set viewport: {e}")));
    }

    apply_prior_cookies(watch, prior_cookies).await?;
    let baseline = if config.cookies_enabled {
        page_cookies(watch).await?
    } else {
        Vec::new()
    };

    let rendered = render(url, config, page, watch, want_screenshot, deadline).await;
    // ~keep Read once the requests the check has taken are judged, so a request sent at the end
    // ~keep of `extra_wait` is not missed while its DNS lookup runs.
    let refused = watch.refused_urls().await;
    // ~keep A main-frame navigation the policy refused leaves Chrome's error page in place of
    // ~keep the page, so it fails the fetch even when the navigation `goto` waited for succeeded:
    // ~keep the refused one can come during the load or after it, during `extra_wait`. It is
    // ~keep checked before the render's own result, which fails on that same error page. Any other
    // ~keep refused request keeps the page and is listed on it.
    if let Some((blocked_url, reason)) = watch.blocked_navigation() {
        return Err(CrawlError::ssrf_violation(blocked_url, reason));
    }
    let mut rendered = rendered?;
    rendered.cookies = page_cookies(watch).await?;
    if config.cookies_enabled {
        rendered.result_cookies = result_cookie_delta(&baseline, &rendered.cookies, url, &rendered.response.final_url);
        rendered.baseline_cookies = baseline;
    }
    rendered.refused = refused;
    Ok(rendered)
}

/// Navigate `page` to `url` under `watch` and read the rendered page.
///
/// ~keep The watch stays on until the HTML is read, so a page that navigates during
/// ~keep `extra_wait` (a challenge page that moves to the real page, for example) reports the
/// ~keep status and headers of the new document. They are those of the main-frame document
/// ~keep committed when they are read. A response Chrome does not commit (a 204, a 2xx download)
/// ~keep leaves the previous document in place, and its status with it. The HTML and the status
/// ~keep are those of one committed document. When that document is Chrome's own error page, its
/// ~keep HTML is never the page.
async fn render(
    url: &str,
    config: &CrawlConfig,
    page: &chromiumoxide::Page,
    watch: &Watch,
    want_screenshot: bool,
    deadline: tokio::time::Instant,
) -> Result<BrowserPage, CrawlError> {
    let timeout = config.browser.timeout;
    let navigation_started = tokio::time::Instant::now();
    let navigation = tokio::time::timeout(timeout, async {
        watch
            .goto(page, url)
            .await
            .map_err(|e| CrawlError::browser_error(format!("navigation failed: {e}")))?;

        if watch.has_intentional_terminal_response() {
            return Ok(());
        }
        wait_for_ready(page, config)
            .await
            .map_err(|e| CrawlError::browser_error(format!("wait failed: {e}")))?;

        Ok::<(), CrawlError>(())
    })
    .await;

    watch.settle().await;
    let mut intercepted = watch.take_outcome();
    if let Some((blocked_url, reason)) = watch.blocked_navigation() {
        return Err(CrawlError::ssrf_violation(blocked_url, reason));
    }
    if let Some(stop) = intercepted.take_intentional_terminal() {
        watch.mark_unsettled();
        return Ok(stopped_browser_page(watch, stop));
    }
    if let Err(error) = resolve_navigation_outcome(navigation, watch.blocked_navigation(), timeout) {
        watch.mark_unsettled();
        if matches!(error, CrawlError::BrowserError { .. })
            && let Some(outcome) = answered_error_page(page, watch, watch.redirects_followed(), timeout).await
        {
            return outcome;
        }
        // ~keep A selector wait that timed out did not get the element the caller said the page is
        // ~keep ready with, so a half-rendered page is not a result there.
        let selector_wait = config.browser.wait == BrowserWait::Selector && config.browser.wait_selector.is_some();
        if matches!(error, CrawlError::BrowserTimeout { .. })
            && intercepted.stopped_response.is_none()
            && !selector_wait
        {
            return partial_page(page, watch, config, error, deadline).await;
        }
        return Err(error);
    }
    if let Some(stop) = intercepted.stopped_response {
        if stop.terminal_intercepted {
            watch.mark_unsettled();
        }
        return Ok(stopped_browser_page(watch, stop));
    }

    if config.browser.wait == BrowserWait::NetworkIdle {
        // ~keep `NetworkIdle` is a DOM-quiescence wait, not true CDP zero-in-flight detection: the
        // ~keep load event has fired, and a page that draws the result of its last request shortly
        // ~keep after the response (crawlberg#769) mutates the DOM again. It runs outside the
        // ~keep navigation timeout, on what is left of the budget, so a page that loaded is never
        // ~keep reported partial because it was still settling.
        let remaining = timeout.saturating_sub(navigation_started.elapsed());
        wait_for_dom_quiet(
            page,
            watch,
            config.browser.dom_quiet_window,
            config.browser.dom_quiet_cap,
            remaining,
        )
        .await;
    }
    if let Some(extra) = config.browser.extra_wait {
        tokio::time::sleep(extra).await;
    }
    if config.browser.scroll_containers {
        super::virtual_scroll::harvest_scroll_containers(page).await;
    }
    watch.settle().await;
    if let Some((blocked_url, reason)) = watch.blocked_navigation() {
        return Err(CrawlError::ssrf_violation(blocked_url, reason));
    }
    if let Some(stop) = watch.take_stopped_response_within(timeout).await? {
        if stop.terminal_intercepted {
            watch.mark_unsettled();
        }
        return Ok(stopped_browser_page(watch, stop));
    }
    if let Some(outcome) = recorded_error_page(watch, watch.redirects_followed()) {
        return outcome;
    }

    read_rendered(page, watch, config, want_screenshot, timeout).await
}

/// Read the committed document of `page` within `budget`, and the status and headers recorded for
/// it.
async fn read_rendered(
    page: &chromiumoxide::Page,
    watch: &Watch,
    config: &CrawlConfig,
    want_screenshot: bool,
    budget: Duration,
) -> Result<BrowserPage, CrawlError> {
    // ~keep The screenshot is taken inside the read, so it is of the same committed document as
    // ~keep the HTML, the status and the final URL (crawlberg#318).
    // ~keep The character set is read inside the read too: it is the one Chrome decoded this
    // ~keep document with, and the HTML is that decoded text (crawlberg#606).
    let ((html, charset, screenshot), document) = read_one_document_within(
        budget,
        || committed_document(page),
        || async move {
            let html = page_content(page, "extract HTML").await?;
            let charset = document_charset(page).await;
            Ok((html, charset, capture_screenshot(page, config, want_screenshot).await))
        },
    )
    .await?;
    let recorded = watch.document(&document.loader_id);
    if let Some(failed_url) = document.unreachable_url {
        return error_page_outcome(failed_url, recorded, watch.redirects_followed());
    }
    let (status, headers, redirected) = recorded.map_or_else(
        || (RENDERED_PAGE_STATUS, HashMap::new(), false),
        |doc| (doc.status, doc.headers, doc.redirects > 0),
    );

    // ~keep Chrome follows redirects itself, so the document it committed is the base its links
    // ~keep resolve against.
    let final_url = document.url;

    let body_bytes = html.as_bytes().to_vec();
    // ~keep Read after the extra wait and the page read: a navigation the page starts during
    // ~keep them counts too.
    let redirects = watch.redirects_followed();

    Ok(BrowserPage {
        response: HttpResponse {
            status,
            content_type: RENDERED_PAGE_CONTENT_TYPE.to_owned(),
            body: html,
            body_bytes,
            headers,
            browser_extras: None,
            final_url,
            screenshot,
        },
        redirects,
        redirected,
        refused: Vec::new(),
        baseline_cookies: Vec::new(),
        cookies: Vec::new(),
        result_cookies: Vec::new(),
        text: BodyText::Decoded { charset },
        partial: None,
    })
}

/// The page as it is when `browser.timeout` elapsed before the load finished, marked partial, or
/// `timeout_error` when no usable document can be read from it.
///
/// ~keep A page whose image never finishes loading has its text from the start, so the timeout
/// ~keep must not drop it (crawlberg#779). Usable means the main frame shows a real document with
/// ~keep something in its body; Chrome's error page, a blank document and a failed read all keep
/// ~keep the timeout as the outcome. `extra_wait` and the response checks are skipped: the time is spent.
async fn partial_page(
    page: &chromiumoxide::Page,
    watch: &Watch,
    config: &CrawlConfig,
    timeout_error: CrawlError,
    deadline: tokio::time::Instant,
) -> Result<BrowserPage, CrawlError> {
    // ~keep The read runs past `browser.timeout`, inside the fetch's overall deadline, and is
    // ~keep bounded by what is left of it so that the deadline never cuts it off: that would
    // ~keep surface the generic overall-deadline error in place of the navigation timeout. A read
    // ~keep the deadline leaves no room for keeps the navigation timeout as the outcome.
    let normal_budget = PARTIAL_READ_BUDGET.min(config.browser.timeout);
    let room = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .saturating_sub(PARTIAL_READ_DEADLINE_MARGIN);
    let budget = normal_budget.min(room);
    if budget.is_zero() {
        return Err(timeout_error);
    }
    let deadline_limited = budget < normal_budget;
    // ~keep No screenshot: the page is still loading, and a stalled capture would fail the read and
    // ~keep lose the HTML that is the point of a partial result.
    let mut read = match read_rendered(page, watch, config, false, budget).await {
        Ok(read) if has_body_content(&read.response.body) => read,
        Ok(_) => return Err(timeout_error),
        Err(read_error) => {
            tracing::debug!(error = %read_error, "no document could be read from the page at the timeout");
            // ~keep A read that itself timed out names what stalled (a saturated renderer), which
            // ~keep the navigation timeout does not.
            return Err(
                if !deadline_limited && matches!(read_error, CrawlError::BrowserTimeout { .. }) {
                    read_error
                } else {
                    timeout_error
                },
            );
        }
    };
    tracing::warn!(
        url = %crate::net::redact::redact_url_for_span(&read.response.final_url),
        timeout = ?config.browser.timeout,
        "browser timed out before the page finished loading; returning the content rendered so far"
    );
    read.partial = Some(format!(
        "partial: the page did not finish loading within {:?}; this is the content rendered at the timeout",
        config.browser.timeout
    ));
    Ok(read)
}

/// Whether `html` has visible content in its body: text outside script, style, noscript and
/// template, or a content element. A shell of empty containers and scripts is not a page.
fn has_body_content(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    let Some(start) = body_start(&lower) else {
        return false;
    };
    let Some(open_end) = lower[start..].find('>') else {
        return false;
    };
    let inner = &lower[start + open_end + 1..];
    let inner = inner.rfind("</body>").map_or(inner, |end| &inner[..end]);
    visible_content(inner)
}

/// The offset of the `<body` tag, matched at a tag boundary so `<bodyguard>` is not a body.
fn body_start(lower: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(found) = lower[from..].find("<body") {
        let at = from + found;
        match lower.as_bytes().get(at + "<body".len()) {
            Some(b'>' | b'/') => return Some(at),
            Some(byte) if byte.is_ascii_whitespace() => return Some(at),
            _ => from = at + "<body".len(),
        }
    }
    None
}

const CONTENT_ELEMENTS: [&str; 16] = [
    "img", "a", "p", "h1", "h2", "h3", "h4", "h5", "h6", "table", "li", "pre", "video", "canvas", "svg", "picture",
];
const HIDDEN_ELEMENTS: [&str; 4] = ["script", "style", "noscript", "template"];

fn visible_content(mut rest: &str) -> bool {
    while let Some(open) = rest.find('<') {
        if !rest[..open].trim().is_empty() {
            return true;
        }
        let tag = &rest[open + 1..];
        let name: String = tag.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
        if let Some(hidden) = HIDDEN_ELEMENTS.iter().find(|hidden| **hidden == name) {
            let close = format!("</{hidden}");
            let Some(end) = tag.find(&close) else {
                return false;
            };
            let after = &tag[end..];
            rest = after.find('>').map_or("", |gt| &after[gt + 1..]);
            continue;
        }
        if CONTENT_ELEMENTS.contains(&name.as_str()) {
            return true;
        }
        rest = tag.find('>').map_or("", |gt| &tag[gt + 1..]);
    }
    !rest.trim().is_empty()
}

fn stopped_browser_page(watch: &Watch, stop: StoppedResponse) -> BrowserPage {
    let redirects = watch.redirects_followed();
    undecoded_page(stop, redirects, redirects > 0)
}

/// The page for a response the navigation did not show as a document. Its body, if it has
/// one, is the bytes the server sent, so its character set is still to be decided.
fn undecoded_page(stop: StoppedResponse, redirects: usize, redirected: bool) -> BrowserPage {
    BrowserPage {
        response: stopped_response(stop),
        redirects,
        redirected,
        refused: Vec::new(),
        baseline_cookies: Vec::new(),
        cookies: Vec::new(),
        result_cookies: Vec::new(),
        text: BodyText::Undecoded,
        partial: None,
    }
}

/// The outcome of a navigation that failed on Chrome's error page for a response the server
/// sent, or `None` when the main frame shows no error page or no response was recorded for it.
///
/// ~keep A navigation `goto` reports as failed can still have committed Chrome's error page for a
/// ~keep response the server sent: Chrome fails a seed that answers an error status with an empty
/// ~keep body with `ERR_HTTP_RESPONSE_CODE_FAILURE`. The server did answer, so the response decides
/// ~keep the outcome as it does for a late navigation that ends on the error page.
async fn answered_error_page(
    page: &chromiumoxide::Page,
    watch: &Watch,
    redirects: usize,
    budget: Duration,
) -> Option<Result<BrowserPage, CrawlError>> {
    if let Some(outcome) = recorded_error_page(watch, redirects) {
        return Some(outcome);
    }
    let document = match tokio::time::timeout(budget, committed_document(page)).await {
        Ok(Ok(document)) => document,
        Ok(Err(_)) => return None,
        Err(_) => {
            return Some(Err(CrawlError::browser_timeout(format!(
                "browser timed out after {budget:?} classifying the committed error page"
            ))));
        }
    };
    let failed_url = document.unreachable_url?;
    let recorded = watch.document(&document.loader_id)?;
    Some(error_page_outcome(failed_url, Some(recorded), redirects))
}

fn recorded_error_page(watch: &Watch, redirects: usize) -> Option<Result<BrowserPage, CrawlError>> {
    let (failed_url, recorded) = watch.committed_error_response()?;
    Some(error_page_outcome(failed_url, Some(recorded), redirects))
}

/// The outcome of a main frame that committed Chrome's error page for `failed_url`, whose
/// response, if one arrived, is `recorded`. `redirects` are the redirects the main frame followed.
///
/// ~keep The error page is Chrome's, never the server's content. When an error response arrived,
/// ~keep it is reported with its status and headers and no body, and HTTP mode's status handling
/// ~keep decides on it: a 404 or 500 raises the same error, and a 400 or 501 is a page. A 2xx
/// ~keep response on this page means Chrome could not read its body, so it is a browser error.
/// ~keep A late navigation's own redirects decide whether a 404 is a page, not the seed's. A
/// ~keep navigation that got no response fails with a browser error.
fn error_page_outcome(
    failed_url: String,
    recorded: Option<DocumentResponse>,
    redirects: usize,
) -> Result<BrowserPage, CrawlError> {
    let Some(recorded) = recorded else {
        return Err(error_page_error(&failed_url));
    };
    if (200..300).contains(&recorded.status) {
        return Err(CrawlError::browser_error(format!(
            "Chrome could not read the body of the HTTP {} response from {}",
            recorded.status,
            crate::net::redact_url_credentials(&failed_url)
        )));
    }
    let redirected = recorded.redirects > 0;
    let response = StoppedResponse {
        url: failed_url,
        status: recorded.status,
        headers: recorded.headers,
        body: String::new(),
        body_bytes: Vec::new(),
        request_id: None,
        terminal_intercepted: false,
        ready: true,
    };
    Ok(undecoded_page(response, redirects, redirected))
}

/// The response a navigation stopped on, as the HTTP fetch path reports it.
fn stopped_response(stop: StoppedResponse) -> HttpResponse {
    let content_type = stop
        .headers
        .get("content-type")
        .and_then(|values| values.first())
        .cloned()
        .unwrap_or_default();
    HttpResponse {
        status: stop.status,
        content_type,
        body: stop.body,
        body_bytes: stop.body_bytes,
        headers: stop.headers,
        browser_extras: None,
        final_url: stop.url,
        screenshot: None,
    }
}

/// Set the page's user agent, if one is configured or implied by stealth mode.
async fn apply_user_agent(page: &chromiumoxide::Page, config: &CrawlConfig, stealth: bool) -> Result<(), CrawlError> {
    let resolved_ua = if let Some(ref ua) = config.user_agent {
        ua.clone()
    } else if stealth {
        resolve_default_user_agent().to_string()
    } else {
        "".to_string()
    };

    if resolved_ua.is_empty() {
        return Ok(());
    }
    let mut params = chromiumoxide::cdp::browser_protocol::emulation::SetUserAgentOverrideParams::new(&resolved_ua);
    params.user_agent_metadata = super::user_agent::metadata(&resolved_ua);
    page.execute(params)
        .await
        .map_err(|e| CrawlError::browser_error(format!("failed to set user agent: {e}")))?;
    Ok(())
}

/// Turn the navigation result and the interceptor's verdict into one error.
///
/// ~keep Only a refused main-frame document takes precedence over the navigation
/// error or timeout: Chrome can report that refusal as a generic navigation failure.
/// A refused subresource must leave the main document's own outcome intact.
fn resolve_navigation_outcome(
    navigation: Result<Result<(), CrawlError>, tokio::time::error::Elapsed>,
    blocked_navigation: Option<(String, String)>,
    timeout: Duration,
) -> Result<(), CrawlError> {
    let navigation_error = match navigation {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(error)) => error,
        Err(_) => CrawlError::browser_timeout(format!("browser timed out after {timeout:?}")),
    };
    if let Some((blocked_url, reason)) = blocked_navigation {
        // ~keep Built through `ssrf_violation`, never a struct literal. `ssrf_intercept` records
        // ~keep a URL with userinfo without it, and `ssrf_violation` redacts again as the last
        // ~keep guard before API error bodies, MCP error payloads and tracing fields.
        // ~keep xberg-io/crawlberg#180.
        return Err(CrawlError::ssrf_violation(blocked_url, reason));
    }
    Err(navigation_error)
}

/// Capture a PNG of the current viewport, when the caller asked for one.
async fn capture_screenshot(
    page: &chromiumoxide::Page,
    config: &CrawlConfig,
    want_screenshot: bool,
) -> Option<Vec<u8>> {
    // ~keep Gated on the CALLER wanting the bytes, not merely on the config flag. Only
    // scrape()'s dedicated path consumes a screenshot; every other caller converts through
    // browser_http_to_crawl, which has nowhere to put it. Reading the flag alone meant a
    // crawl paid a full CDP screenshot round-trip per page and then discarded every one.
    if !(want_screenshot && config.capture_screenshot) {
        return None;
    }
    let params = ScreenshotParams::builder()
        .format(CaptureScreenshotFormat::Png)
        .full_page(false)
        .build();
    // ~keep Bounded because Chrome can leave a screenshot unanswered while the page keeps
    // ~keep replacing its document, which held the fetch until its deadline.
    match tokio::time::timeout(SCREENSHOT_TIMEOUT, page.screenshot(params)).await {
        Ok(Ok(bytes)) => Some(bytes),
        Ok(Err(e)) => {
            // ~keep A failed screenshot must not fail an otherwise-successful page fetch;
            // ~keep the caller still gets HTML, just no image.
            tracing::warn!(error = %e, "failed to capture page screenshot; continuing without one");
            None
        }
        Err(_) => {
            tracing::warn!(timeout = ?SCREENSHOT_TIMEOUT, "page screenshot timed out; continuing without one");
            None
        }
    }
}

/// Wait for the page to be ready based on the configured wait strategy.
async fn wait_for_ready(
    page: &chromiumoxide::Page,
    config: &CrawlConfig,
) -> Result<(), chromiumoxide::error::CdpError> {
    match config.browser.wait {
        BrowserWait::NetworkIdle => {}
        BrowserWait::Selector => {
            if let Some(ref selector) = config.browser.wait_selector {
                wait_for_selector(page, selector).await?;
            } else {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
        BrowserWait::Fixed => {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    Ok(())
}

/// Wait until the document has had no DOM mutation for `quiet_window`, or `configured_cap`
/// (at most `budget`) has passed, whichever comes first. It returns silently when the budget ends.
///
/// ~keep Failing to observe (a navigation destroyed the script's context, or Chrome did not
/// ~keep answer) falls back to the fixed settle delay the wait used before: the page is still
/// ~keep read, and the failure is not a reason to fail the fetch.
async fn wait_for_dom_quiet(
    page: &chromiumoxide::Page,
    watch: &Watch,
    quiet_window: Duration,
    configured_cap: Duration,
    budget: Duration,
) {
    let cap = configured_cap.min(budget);
    if cap.is_zero() {
        return;
    }
    // ~keep A blocked renderer delays polling as well as mutations; that unobserved time is not DOM quiet.
    let script = format!(
        "new Promise(resolve => {{
           const quiet = {quiet}, cap = {cap};
           const start = performance.now();
           let last = start, checked = start;
           const observer = new MutationObserver(() => {{ last = performance.now(); }});
           observer.observe(document, {{ childList: true, subtree: true, characterData: true }});
           const check = () => {{
             const now = performance.now();
             last = Math.min(now, last + Math.max(0, now - checked - 25));
             checked = now;
             if (now - last >= quiet || now - start >= cap) {{ observer.disconnect(); resolve(true); }}
             else {{ setTimeout(check, 25); }}
           }};
           setTimeout(check, 25);
         }})",
        quiet = quiet_window.as_millis(),
        cap = cap.as_millis(),
    );
    let params = match EvaluateParams::builder().expression(script).await_promise(true).build() {
        Ok(params) => params,
        Err(error) => {
            tracing::debug!(
                error,
                "could not build the DOM quiescence script; using a fixed settle delay"
            );
            tokio::time::sleep(DOM_QUIET_FALLBACK.min(cap)).await;
            return;
        }
    };
    // ~keep A response Chrome does not commit (204, 304) leaves no document to observe, and the
    // ~keep script then never runs; the stopped response ends the wait, as the navigation is over.
    let stopped = async {
        while !watch.has_stopped_response() {
            tokio::time::sleep(DOM_QUIET_STOP_POLL).await;
        }
    };
    // ~keep The bound is the cap plus a margin for the round trip: a renderer too busy to run the
    // ~keep script must not hold the fetch past the budget this wait was given.
    let observe = tokio::time::timeout(cap.saturating_add(DOM_QUIET_ANSWER_MARGIN), page.evaluate(params));
    tokio::select! {
        observed = observe => {
            if let Ok(Err(error)) = observed {
                tracing::debug!(%error, "DOM quiescence wait failed; using a fixed settle delay");
                tokio::time::sleep(DOM_QUIET_FALLBACK.min(cap)).await;
            }
        }
        () = stopped => {}
    }
}

/// Set the viewport (device metrics) via CDP Emulation.setDeviceMetricsOverride.
async fn set_viewport(page: &chromiumoxide::Page, width: u32, height: u32) -> Result<(), Box<dyn std::error::Error>> {
    let params = SetDeviceMetricsOverrideParams::builder()
        .width(width)
        .height(height)
        .device_scale_factor(1.0)
        .build()?;

    page.execute(params).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TIMEOUT: Duration = Duration::from_secs(7);

    fn render_fixture_browser<T, E: std::fmt::Display>(
        test_name: &str,
        result: Result<T, E>,
        chrome_required: bool,
    ) -> Option<T> {
        if chrome_required {
            Some(result.unwrap_or_else(|error| panic!("{test_name}: required Chrome must launch: {error}")))
        } else {
            crate::browser_pool::tests::expect_chrome_or_skip(test_name, result)
        }
    }

    #[test]
    fn a_required_render_fixture_must_not_skip_missing_chrome() {
        let outcome = std::panic::catch_unwind(|| {
            render_fixture_browser::<(), _>(
                "a_required_render_fixture_must_not_skip_missing_chrome",
                Err("could not auto detect a chrome executable"),
                true,
            )
        });
        assert!(outcome.is_err(), "CI must fail when the required browser is missing");
    }

    #[test]
    fn an_optional_local_render_fixture_can_skip_missing_chrome() {
        let result = render_fixture_browser::<(), _>(
            "an_optional_local_render_fixture_can_skip_missing_chrome",
            Err("could not auto detect a chrome executable"),
            false,
        );
        assert!(result.is_none());
    }

    fn elapsed() -> tokio::time::error::Elapsed {
        // ~keep `Elapsed` has no public constructor, so the only way to obtain one is to
        // ~keep let a zero-duration timeout actually expire.
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime")
            .block_on(async {
                tokio::time::timeout(Duration::ZERO, std::future::pending::<()>())
                    .await
                    .expect_err("a zero timeout over a pending future must elapse")
            })
    }

    fn blocked() -> Option<(String, String)> {
        Some((
            "http://169.254.169.254/".to_owned(),
            "cloud metadata address".to_owned(),
        ))
    }

    /// A blocked request whose URL carries `user:pass@` userinfo.
    ///
    /// ~keep `ssrf_intercept` records such a URL without its userinfo, so this pins the last
    /// ~keep guard: a URL that arrives here with userinfo anyway is still redacted.
    fn blocked_with_credentials() -> Option<(String, String)> {
        Some((
            "https://user:secret@10.0.0.1/".to_owned(),
            "denied by SSRF policy: private_network".to_owned(),
        ))
    }

    #[test]
    fn an_empty_blocked_url_list_sends_no_command() {
        assert!(blocked_urls_command(&[]).is_none());
        let patterns = ["*.png".to_owned(), "*://ads.example/*".to_owned()];
        let command = blocked_urls_command(&patterns).expect("a list with patterns sends the command");
        assert_eq!(command.urls, patterns);
    }

    #[test]
    fn the_command_that_clears_the_patterns_of_a_kept_page_carries_an_empty_list() {
        let empty = serde_json::to_value(BlockedUrls { urls: Vec::new() }).expect("serialize empty patterns");
        assert_eq!(empty, serde_json::json!({"urls": []}));
    }

    #[test]
    fn a_successful_navigation_with_nothing_blocked_is_ok() {
        assert!(resolve_navigation_outcome(Ok(Ok(())), None, TEST_TIMEOUT).is_ok());
    }

    #[test]
    fn a_successful_navigation_wins_even_if_a_subresource_was_blocked() {
        assert!(
            resolve_navigation_outcome(Ok(Ok(())), blocked(), TEST_TIMEOUT).is_ok(),
            "a blocked subresource must not fail a navigation that otherwise succeeded"
        );
    }

    #[test]
    fn a_refused_main_document_is_reported_instead_of_the_navigation_error() {
        let navigation = Ok(Err(CrawlError::browser_error("navigation failed: net::ERR_FAILED")));
        let error = resolve_navigation_outcome(navigation, blocked(), TEST_TIMEOUT)
            .expect_err("a refused main-frame document must surface as an error");

        match error {
            CrawlError::SsrfPolicyViolation { url, reason, .. } => {
                assert_eq!(url, "http://169.254.169.254/");
                assert_eq!(reason, "cloud metadata address");
            }
            other => panic!("expected an SSRF policy violation, got: {other:?}"),
        }
    }

    #[test]
    fn a_refused_main_document_is_reported_instead_of_the_timeout() {
        let error = resolve_navigation_outcome(Err(elapsed()), blocked(), TEST_TIMEOUT)
            .expect_err("a refused main-frame document must surface as an error");

        assert!(
            matches!(error, CrawlError::SsrfPolicyViolation { .. }),
            "a timeout with a refused main-frame document must report that refusal, got: {error:?}"
        );
    }

    #[test]
    fn a_navigation_error_with_nothing_blocked_is_reported_verbatim() {
        let navigation = Ok(Err(CrawlError::browser_error("navigation failed: boom")));
        let error = resolve_navigation_outcome(navigation, None, TEST_TIMEOUT).expect_err("must be an error");

        assert!(
            error.to_string().contains("navigation failed: boom"),
            "the original navigation error must be preserved, got: {error}"
        );
    }

    #[test]
    fn only_a_document_with_something_in_its_body_is_partial_content() {
        for (html, expected) in [
            ("<html><head></head><body><p>text</p></body></html>", true),
            ("<HTML><BODY class=\"a\"><img src=x></BODY></HTML>", true),
            ("<html><head></head><body></body></html>", false),
            ("<html><head></head><body>  \n </body></html>", false),
            ("<html><head><title>t</title></head></html>", false),
            ("", false),
            ("<body><div id=root></div><script src=app.js></script></body>", false),
            ("<body><div id=root><div></div></div><style>p{}</style></body>", false),
            ("<body><noscript><p>enable js</p></noscript></body>", false),
            ("<body><script>var a = '<p>x</p>';</script></body>", false),
            ("<body><template><p>x</p></template></body>", false),
            ("<bodyguard><p>x</p></bodyguard>", false),
            ("<body><script>1</script><div>text</div></body>", true),
            ("<body><div><h1></h1></div></body>", true),
            ("<body><div class=x></div><video src=a></video></body>", true),
        ] {
            assert_eq!(has_body_content(html), expected, "{html}");
        }
    }

    #[test]
    fn a_timeout_with_nothing_blocked_reports_the_browser_timeout() {
        let error = resolve_navigation_outcome(Err(elapsed()), None, TEST_TIMEOUT).expect_err("must be an error");

        assert!(
            matches!(error, CrawlError::BrowserTimeout { .. }),
            "expected a browser timeout, got: {error:?}"
        );
        assert!(
            error.to_string().contains("7s"),
            "the timeout message must name the configured timeout, got: {error}"
        );
    }

    #[test]
    fn a_blocked_url_with_userinfo_is_reported_with_its_credentials_redacted() {
        let navigation = Ok(Err(CrawlError::browser_error("navigation failed: net::ERR_FAILED")));
        let error = resolve_navigation_outcome(navigation, blocked_with_credentials(), TEST_TIMEOUT)
            .expect_err("a refused main-frame document must surface as an error");

        let CrawlError::SsrfPolicyViolation { url, .. } = &error else {
            panic!("expected an SSRF policy violation, got: {error:?}");
        };
        assert_eq!(
            url.as_str(),
            "https://***:***@10.0.0.1/",
            "the refused URL must be stored credential-redacted"
        );
        assert!(
            !error.to_string().contains("secret"),
            "the rendered error must not carry the refused URL's password, got: {error}"
        );
    }

    fn error_page(status: u16, redirects: usize) -> Result<HttpResponse, CrawlError> {
        let recorded = DocumentResponse {
            url: "https://example.com/dl".to_owned(),
            status,
            headers: HashMap::from([("content-type".to_owned(), vec!["text/plain".to_owned()])]),
            redirects,
        };
        let page = error_page_outcome("https://example.com/dl".to_owned(), Some(recorded), 0)
            .expect("a response the server sent is reported");
        crate::http::rendered_status_outcome(page.response, page.redirected, &CrawlConfig::default())
    }

    #[test]
    fn an_error_page_with_a_response_is_handled_as_http_mode_handles_its_status() {
        let url = "https://example.com/dl";
        for status in [400_u16, 405, 409, 413, 422, 451, 501, 505, 511, 599] {
            let page = error_page(status, 0).unwrap_or_else(|error| panic!("{status} is a page: {error:?}"));
            assert_eq!(
                (
                    page.status,
                    page.body.as_str(),
                    page.final_url.as_str(),
                    page.content_type.as_str()
                ),
                (status, "", url, "text/plain"),
                "{status}"
            );
        }
        for status in [401_u16, 404, 408, 410, 429, 500, 502, 503, 504] {
            let Err(error) = error_page(status, 0) else {
                panic!("HTTP mode raises {status} as an error");
            };
            let expected = crate::http::status_error(status, url).expect("an error status");
            assert_eq!(format!("{error:?}"), format!("{expected:?}"), "{status}");
        }
        for status in [408_u16, 429, 500, 502, 503, 504] {
            let Err(error) = error_page(status, 0) else {
                panic!("HTTP mode raises {status} as an error");
            };
            assert!(
                crate::http::should_retry_error(&error, &[status]),
                "retry_codes [{status}] must see the status of {error:?}"
            );
        }
    }

    #[test]
    fn an_error_page_404_requires_soft_errors_even_after_a_redirect() {
        for redirects in [0, 1] {
            assert!(matches!(error_page(404, redirects), Err(CrawlError::NotFound { .. })));
        }
    }

    #[test]
    fn an_error_page_without_a_response_is_a_browser_error() {
        let error = error_page_outcome("https://user:s3cretpw@example.com/gone".to_owned(), None, 0)
            .err()
            .expect("no response arrived");
        let CrawlError::BrowserError { message, .. } = &error else {
            panic!("got {error:?}");
        };
        assert!(
            message.contains("example.com/gone") && !message.contains("s3cretpw"),
            "{message}"
        );
    }

    #[test]
    fn an_error_page_for_a_success_response_names_its_status() {
        let recorded = DocumentResponse {
            url: "https://example.com/broken".to_owned(),
            status: 200,
            headers: HashMap::new(),
            redirects: 0,
        };
        let error = match error_page_outcome("https://user:s3cretpw@example.com/broken".to_owned(), Some(recorded), 0) {
            Ok(_) => panic!("Chrome did not render the successful response"),
            Err(error) => error,
        };
        let CrawlError::BrowserError { message, .. } = error else {
            panic!("got {error:?}");
        };
        assert!(
            message.contains("HTTP 200") && message.contains("example.com/broken"),
            "{message}"
        );
        assert!(!message.contains("s3cretpw"), "{message}");
    }

    /// A real Chrome with the firewall and a watch as the pool builds them, and a site where `/one`
    /// answers 201 and `/two` 203, each with its own text and background colour.
    struct RenderFixture {
        base: String,
        config: CrawlConfig,
        browser: std::sync::Arc<chromiumoxide::Browser>,
        firewall: crate::ssrf_intercept::BrowserFirewall,
        page: chromiumoxide::Page,
        watch: Watch,
        _site: wiremock::MockServer,
    }

    async fn launch_render_fixture_browser(
        test_name: &str,
        dir: std::path::PathBuf,
    ) -> Option<(chromiumoxide::Browser, chromiumoxide::Handler)> {
        let mut builder = chromiumoxide::browser::BrowserConfig::builder()
            .no_sandbox()
            .new_headless_mode()
            .user_data_dir(dir);
        if let Some(path) = crate::browser_pool::chrome_executable(None) {
            builder = builder.chrome_executable(path);
        }
        let launched = match crate::browser_pool::apply_default_args(builder, &[]).build() {
            Ok(config) => chromiumoxide::Browser::launch(config).await.map_err(|e| e.to_string()),
            Err(error) => Err(error),
        };
        let chrome_required =
            std::env::var_os("CI").is_some() || std::env::var_os("CRAWLBERG_TEST_CHROME_PATH").is_some();
        render_fixture_browser(test_name, launched, chrome_required)
    }

    impl RenderFixture {
        /// Missing Chrome may skip only an unconfigured local run; CI requires it.
        #[allow(
            clippy::print_stderr,
            reason = "test-only skip announcement, matching tests/common/mod.rs's convention"
        )]
        async fn start(test_name: &str) -> Option<Self> {
            use std::sync::Arc;

            use wiremock::matchers::{method, path};
            use wiremock::{Mock, MockServer, ResponseTemplate};

            use crate::ssrf_intercept::{BrowserFirewall, BrowserOrigin, PageContext};

            let site = MockServer::start().await;
            for (route, status, colour) in [("/one", 201, "red"), ("/two", 203, "blue")] {
                let selector_marker = if route == "/two" {
                    " data-selector-ready=\"yes\""
                } else {
                    ""
                };
                Mock::given(method("GET"))
                    .and(path(route))
                    .respond_with(ResponseTemplate::new(status).set_body_raw(
                        format!(
                            "<html><body{selector_marker} style=\"background:{colour}\"><p>doc{route}</p></body></html>"
                        ),
                        "text/html",
                    ))
                    .mount(&site)
                    .await;
            }
            Mock::given(method("GET"))
                .and(path("/slow-image"))
                .respond_with(ResponseTemplate::new(200).set_body_raw(
                    "<html><body><p>text of a page still loading</p><img src=\"/slow.gif\"></body></html>",
                    "text/html",
                ))
                .mount(&site)
                .await;
            Mock::given(method("GET"))
                .and(path("/slow.gif"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(b"GIF89a".to_vec(), "image/gif")
                        .set_delay(Duration::from_secs(60)),
                )
                .mount(&site)
                .await;
            let base = site.uri().replace("127.0.0.1", "localhost");
            let dir = std::env::temp_dir().join(format!("crawlberg-{test_name}-{}", std::process::id()));
            let (browser, handler) = launch_render_fixture_browser(test_name, dir).await?;
            crate::browser_pool::spawn_handler(handler);
            let browser = Arc::new(browser);
            let mut config = CrawlConfig::builder()
                .ssrf_allowlist_host(crate::net::ssrf::HostMatcher::exact("localhost"))
                .build();
            config.capture_screenshot = true;
            let firewall =
                BrowserFirewall::start(Arc::clone(&browser), BrowserOrigin::Launched, PageContext::of(&config))
                    .await
                    .expect("the listener must start");
            let page = firewall.handle().new_page(None, None).await.expect("page");
            let watch = firewall
                .handle()
                .watch(&page, &config, 10)
                .await
                .expect("the watch must start");
            Some(Self {
                base,
                config,
                browser,
                firewall,
                page,
                watch,
                _site: site,
            })
        }

        fn url(&self, route: &str) -> String {
            format!("{}{route}", self.base)
        }

        /// Renders `/one`.
        async fn render(&self, want_screenshot: bool) -> Result<BrowserPage, CrawlError> {
            render(
                &self.url("/one"),
                &self.config,
                &self.page,
                &self.watch,
                want_screenshot,
                tokio::time::Instant::now() + Duration::from_secs(600),
            )
            .await
        }

        /// A screenshot of `route` once it has loaded, taken as the render takes one.
        async fn screenshot_of(&self, route: &str) -> Vec<u8> {
            self.page.goto(self.url(route)).await.expect("the page must load");
            capture_screenshot(&self.page, &self.config, true)
                .await
                .expect("the screenshot must be taken")
        }

        async fn stop(self) {
            self.watch.close().await;
            self.firewall.stop().await;
            if let Some(mut browser) = std::sync::Arc::into_inner(self.browser) {
                let _ = browser.close().await;
                let _ = browser.wait().await;
            }
        }
    }

    /// The route whose document `response` holds, by its HTML, and that route's status.
    fn rendered_route(response: &HttpResponse) -> (&'static str, u16) {
        if response.body.contains("doc/one") {
            ("/one", 201)
        } else {
            ("/two", 203)
        }
    }

    /// A document replacement between `DOM.getDocument` and `DOM.querySelector` invalidates the
    /// old root. The selector wait retries the concrete stale-node protocol error, then finds the
    /// selector in the replacement document. ~keep
    #[tokio::test(flavor = "multi_thread")]
    async fn selector_wait_retries_when_the_document_root_was_replaced() {
        let test_name = "selector_wait_retries_when_the_document_root_was_replaced";
        let Some(fixture) = RenderFixture::start(test_name).await else {
            return;
        };
        fixture
            .page
            .goto(fixture.url("/one"))
            .await
            .expect("the first document must load");
        let (waited, retries) = crate::chrome_frame::STALE_SELECTOR_ROOT_RETRIES
            .scope(std::cell::Cell::new(0), async {
                let waited = crate::chrome_frame::NAVIGATE_AFTER_SELECTOR_ROOT
                    .scope(
                        std::cell::Cell::new(Some(fixture.url("/two"))),
                        wait_for_selector(&fixture.page, "[data-selector-ready='yes']"),
                    )
                    .await;
                let retries = crate::chrome_frame::STALE_SELECTOR_ROOT_RETRIES.with(std::cell::Cell::get);
                (waited, retries)
            })
            .await;
        fixture.stop().await;

        waited.expect("the selector wait must retry against the replacement document");
        assert_eq!(retries, 1, "the stale-root recovery branch must run exactly once");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn selector_wait_rechecks_after_its_first_confirmed_miss() {
        let test_name = "selector_wait_rechecks_after_its_first_confirmed_miss";
        let Some(fixture) = RenderFixture::start(test_name).await else {
            return;
        };
        let mut config = fixture.config.clone();
        config.browser.wait = BrowserWait::Selector;
        config.browser.wait_selector = Some("[data-selector-ready='yes']".to_owned());
        let url = fixture.url("/one");
        let rendered = render(
            &url,
            &config,
            &fixture.page,
            &fixture.watch,
            false,
            tokio::time::Instant::now() + Duration::from_secs(600),
        );
        let (rendered, hook_runs) =
            crate::chrome_frame::with_after_selector_miss("document.body.dataset.selectorReady = 'yes'", rendered)
                .await;
        fixture.stop().await;

        let rendered = rendered.expect("the selector added after the first miss must be found");
        assert_eq!(hook_runs, 1, "the first confirmed miss must trigger the test hook once");
        assert!(rendered.response.body.contains("data-selector-ready=\"yes\""));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_blocked_subresource_keeps_the_partial_page_after_navigation_times_out() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let test_name = "a_blocked_subresource_keeps_the_partial_page_after_navigation_times_out";
        let Some(fixture) = RenderFixture::start(test_name).await else {
            return;
        };
        Mock::given(method("GET"))
            .and(path("/blocked-subresource"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                concat!(
                    "<html><body><p>visible partial content</p>",
                    "<img src=\"http://169.254.169.254/blocked.gif\">",
                    "<img src=\"/slow.gif\"></body></html>",
                ),
                "text/html",
            ))
            .mount(&fixture._site)
            .await;
        let mut config = fixture.config.clone();
        config.browser.timeout = Duration::from_secs(2);
        let rendered = render(
            &fixture.url("/blocked-subresource"),
            &config,
            &fixture.page,
            &fixture.watch,
            false,
            tokio::time::Instant::now() + Duration::from_secs(30),
        )
        .await;
        fixture.stop().await;

        let rendered = rendered.expect("a refused image must not hide the partial document");
        assert!(rendered.partial.is_some());
        assert!(rendered.response.body.contains("visible partial content"));
    }

    async fn mount_refused_asset_page(fixture: &RenderFixture, route: &str, assets: &str) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!("<html><body><p>DNS refusal fixture</p>{assets}</body></html>"),
                "text/html",
            ))
            .mount(&fixture._site)
            .await;
    }

    fn assert_dns_subresource_refusal(refusal: Option<(String, String)>, blocked_navigation: Option<(String, String)>) {
        let (url, reason) = refusal.expect("the asset must actually be refused by the DNS policy");
        assert_eq!(url, "http://crawlberg-unresolvable-asset.invalid/blocked.gif");
        assert!(reason.starts_with("dns resolution failed:"), "{reason}");
        assert!(
            blocked_navigation.is_none(),
            "a refused image is not a main-frame refusal"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_dns_refused_subresource_keeps_partial_content_after_navigation_times_out() {
        let test_name = "a_dns_refused_subresource_keeps_partial_content_after_navigation_times_out";
        let Some(fixture) = RenderFixture::start(test_name).await else {
            return;
        };
        mount_refused_asset_page(
            &fixture,
            "/dns-refused-asset",
            concat!(
                "<img src=\"http://crawlberg-unresolvable-asset.invalid/blocked.gif\" ",
                "onerror=\"this.setAttribute('data-asset-error', 'yes')\">",
                "<img src=\"/slow.gif\">",
            ),
        )
        .await;
        let mut config = fixture.config.clone();
        config.browser.timeout = Duration::from_secs(2);
        let started = std::time::Instant::now();
        let rendered = render(
            &fixture.url("/dns-refused-asset"),
            &config,
            &fixture.page,
            &fixture.watch,
            false,
            tokio::time::Instant::now() + TEST_TIMEOUT,
        )
        .await;
        let refusal = fixture.watch.refusal_during(started, Duration::ZERO).await;
        let blocked_navigation = fixture.watch.blocked_navigation();
        fixture.stop().await;
        assert_dns_subresource_refusal(refusal, blocked_navigation);
        let rendered = rendered.expect("a DNS-refused image must not replace the document's timeout outcome");
        assert!(rendered.partial.is_some());
        assert!(rendered.response.body.contains("DNS refusal fixture"));
        assert!(rendered.response.body.contains("data-asset-error=\"yes\""));
    }

    const NAVIGATION_REQUEST_LINE_LIMIT: usize = 1024;

    async fn read_navigation_request(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> std::io::Result<String> {
        use std::io::{Error, ErrorKind};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

        let mut line = Vec::new();
        let mut reader = BufReader::new(stream.take(NAVIGATION_REQUEST_LINE_LIMIT as u64));
        tokio::time::timeout(TEST_TIMEOUT, reader.read_until(b'\n', &mut line))
            .await
            .map_err(|_| Error::new(ErrorKind::TimedOut, "navigation request line timed out"))??;
        if !line.ends_with(b"\r\n") {
            return Err(Error::new(ErrorKind::InvalidData, "incomplete navigation request line"));
        }
        String::from_utf8(line).map_err(|error| Error::new(ErrorKind::InvalidData, error))
    }

    #[tokio::test]
    async fn navigation_failure_fixture_reads_a_fragmented_request_line() {
        use tokio::io::AsyncReadExt;

        let first: &[u8] = b"GET /navigation-";
        let rest: &[u8] = b"failure HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let mut stream = first.chain(rest);
        let request = read_navigation_request(&mut stream)
            .await
            .expect("complete request line");
        assert_eq!(request, "GET /navigation-failure HTTP/1.1\r\n");
    }

    #[tokio::test]
    async fn navigation_failure_fixture_rejects_a_request_line_over_the_limit() {
        let bytes = vec![b'x'; NAVIGATION_REQUEST_LINE_LIMIT + 1];
        let mut stream = bytes.as_slice();
        let error = read_navigation_request(&mut stream)
            .await
            .expect_err("a truncated request line must not count as a complete request");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test(start_paused = true)]
    async fn navigation_failure_fixture_bounds_an_unfinished_request() {
        let (writer, mut reader) = tokio::io::duplex(NAVIGATION_REQUEST_LINE_LIMIT);
        let error = tokio::time::timeout(TEST_TIMEOUT * 2, read_navigation_request(&mut reader))
            .await
            .expect("the fixture's own read deadline must fire first")
            .expect_err("an unfinished request must time out");
        drop(writer);
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    async fn navigation_failure_server() -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind failure fixture");
        let port = listener.local_addr().expect("failure fixture address").port();
        let served = tokio::spawn(async move {
            tokio::time::timeout(TEST_TIMEOUT, async {
                let (mut stream, _) = listener.accept().await.expect("navigation request");
                let request = read_navigation_request(&mut stream)
                    .await
                    .expect("read navigation request");
                stream.shutdown().await.expect("close without an HTTP response");
                request
            })
            .await
            .expect("the failure fixture must receive a complete request before its deadline")
        });
        (format!("http://localhost:{port}/navigation-failure"), served)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_selector_error_survives_a_dns_refused_subresource() {
        let test_name = "a_selector_error_survives_a_dns_refused_subresource";
        let Some(fixture) = RenderFixture::start(test_name).await else {
            return;
        };
        fixture
            .page
            .goto(fixture.url("/one"))
            .await
            .expect("load the selector control page");
        let mut config = fixture.config.clone();
        config.browser.timeout = TEST_TIMEOUT;
        config.browser.wait = BrowserWait::Selector;
        config.browser.wait_selector = Some("[".to_owned());
        let selector_error = wait_for_ready(&fixture.page, &config)
            .await
            .expect_err("an invalid selector must produce a real CDP error");
        assert!(matches!(&selector_error, chromiumoxide::error::CdpError::Chrome(_)));
        let expected = format!("browser: wait failed: {selector_error}");
        mount_refused_asset_page(
            &fixture,
            "/dns-then-selector-error",
            r#"<img src="http://crawlberg-unresolvable-asset.invalid/blocked.gif">"#,
        )
        .await;
        let started = std::time::Instant::now();
        let result = render(
            &fixture.url("/dns-then-selector-error"),
            &config,
            &fixture.page,
            &fixture.watch,
            false,
            tokio::time::Instant::now() + TEST_TIMEOUT,
        )
        .await;
        let refusal = fixture.watch.refusal_during(started, Duration::ZERO).await;
        let blocked_navigation = fixture.watch.blocked_navigation();
        fixture.stop().await;
        assert_dns_subresource_refusal(refusal, blocked_navigation);
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("a refused image must not hide the selector failure"),
        };
        assert!(matches!(error, CrawlError::BrowserError { .. }), "{error:?}");
        assert_eq!(error.to_string(), expected);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_non_timeout_navigation_error_survives_a_dns_refused_subresource() {
        let test_name = "a_non_timeout_navigation_error_survives_a_dns_refused_subresource";
        let Some(fixture) = RenderFixture::start(test_name).await else {
            return;
        };
        let (failed_url, served) = navigation_failure_server().await;
        let assets = format!(
            r#"<img src="http://crawlberg-unresolvable-asset.invalid/blocked.gif" onerror="location.assign('{failed_url}')">"#
        );
        mount_refused_asset_page(&fixture, "/dns-then-navigation-error", &assets).await;
        let mut config = fixture.config.clone();
        config.browser.timeout = TEST_TIMEOUT;
        let started = std::time::Instant::now();
        let result = render(
            &fixture.url("/dns-then-navigation-error"),
            &config,
            &fixture.page,
            &fixture.watch,
            false,
            tokio::time::Instant::now() + TEST_TIMEOUT,
        )
        .await;
        let refusal = fixture.watch.refusal_during(started, Duration::ZERO).await;
        let blocked_navigation = fixture.watch.blocked_navigation();
        fixture.stop().await;
        assert_dns_subresource_refusal(refusal, blocked_navigation);
        let request = tokio::time::timeout(TEST_TIMEOUT, served)
            .await
            .expect("the main-frame request must reach the failure server")
            .expect("failure fixture task");
        assert!(request.contains("/navigation-failure"));
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("the failed main navigation must retain its own error"),
        };
        assert!(matches!(error, CrawlError::BrowserError { .. }), "{error:?}");
        let message = error.to_string();
        assert_eq!(
            message,
            format!("browser: Chrome could not load {failed_url} and showed its own error page")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_blocked_main_document_still_reports_the_ssrf_violation() {
        let test_name = "a_blocked_main_document_still_reports_the_ssrf_violation";
        let Some(fixture) = RenderFixture::start(test_name).await else {
            return;
        };
        let rendered = render(
            "http://169.254.169.254/",
            &fixture.config,
            &fixture.page,
            &fixture.watch,
            false,
            tokio::time::Instant::now() + Duration::from_secs(30),
        )
        .await;
        fixture.stop().await;

        let Err(CrawlError::SsrfPolicyViolation { url, .. }) = rendered else {
            panic!("a refused main document must report its SSRF violation");
        };
        assert_eq!(url, "http://169.254.169.254/");
    }

    /// A page that timed out while loading, with an overall deadline too near for the read of what
    /// it rendered, fails with the navigation timeout and not with the overall-deadline error.
    /// Launches a real Chrome and skips when none is found.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_partial_read_the_overall_deadline_leaves_no_room_for_keeps_the_navigation_timeout() {
        let test_name = "a_partial_read_the_overall_deadline_leaves_no_room_for_keeps_the_navigation_timeout";
        let Some(fixture) = RenderFixture::start(test_name).await else {
            return;
        };
        let mut config = fixture.config.clone();
        config.browser.timeout = Duration::from_secs(1);
        let rendered = render(
            &fixture.url("/slow-image"),
            &config,
            &fixture.page,
            &fixture.watch,
            false,
            tokio::time::Instant::now() + Duration::from_millis(1100),
        )
        .await;
        fixture.stop().await;

        let Err(CrawlError::BrowserTimeout { message, .. }) = rendered else {
            panic!(
                "{test_name}: expected the navigation timeout, got {:?}",
                rendered.map(|_| "a page")
            );
        };
        assert!(!message.contains("overall deadline"), "{test_name}: {message}");
    }

    /// A document committed between the render's read of the HTML and its read of the committed
    /// document does not pair the first document's HTML with the second's status and URL. The
    /// test navigates from `/one` (201) to `/two` (203) right after the HTML read. Launches a real
    /// Chrome and skips when none is found.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_document_committed_after_the_html_read_is_not_paired_with_that_html() {
        let test_name = "a_document_committed_after_the_html_read_is_not_paired_with_that_html";
        let Some(fixture) = RenderFixture::start(test_name).await else {
            return;
        };
        let rendered = crate::chrome_frame::NAVIGATE_AFTER_CONTENT
            .scope(std::cell::Cell::new(Some(fixture.url("/two"))), fixture.render(false))
            .await;
        fixture.stop().await;

        let response = rendered.expect("the render must succeed").response;
        let (route, status) = rendered_route(&response);
        assert_eq!(
            (response.status, response.final_url.ends_with(route)),
            (status, true),
            "{test_name}: the HTML is {route}'s, so the status and URL must be too: {} {} {}",
            response.status,
            response.final_url,
            response.body
        );
        assert_eq!(
            route, "/two",
            "{test_name}: the HTML must be read again from the new document"
        );
    }

    /// A document committed right after the render's read of one document does not give the
    /// render the new document's URL. The test navigates from `/one` to `/two` right after the
    /// read of the committed document that closes the HTML read. Launches a real Chrome and skips
    /// when none is found.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_final_url_is_the_url_of_the_document_the_html_came_from() {
        let test_name = "the_final_url_is_the_url_of_the_document_the_html_came_from";
        let Some(fixture) = RenderFixture::start(test_name).await else {
            return;
        };
        let rendered = crate::chrome_frame::NAVIGATE_AFTER_DOCUMENT_READS
            .scope(
                std::cell::Cell::new(Some((2, fixture.url("/two")))),
                fixture.render(false),
            )
            .await;
        fixture.stop().await;

        let response = rendered.expect("the render must succeed").response;
        let (route, status) = rendered_route(&response);
        assert_eq!(
            (route, response.status),
            ("/one", 201),
            "{test_name}: the navigation comes after the read, so the HTML and status are /one's"
        );
        assert!(
            response.final_url.ends_with("/one"),
            "{test_name}: the HTML is /one's, so the final URL must be too: {} {status}",
            response.final_url
        );
    }

    /// A document committed right after the render's read of one document does not give the
    /// render a screenshot of the new document. The test first takes a screenshot of each page,
    /// then navigates from `/one` to `/two` right after the read of the committed document that
    /// closes the HTML read. Launches a real Chrome and skips when none is found.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_screenshot_is_of_the_document_the_html_came_from() {
        let test_name = "the_screenshot_is_of_the_document_the_html_came_from";
        let Some(fixture) = RenderFixture::start(test_name).await else {
            return;
        };
        let one = fixture.screenshot_of("/one").await;
        let two = fixture.screenshot_of("/two").await;
        let rendered = crate::chrome_frame::NAVIGATE_AFTER_DOCUMENT_READS
            .scope(
                std::cell::Cell::new(Some((2, fixture.url("/two")))),
                fixture.render(true),
            )
            .await;
        fixture.stop().await;

        assert_ne!(one, two, "{test_name}: the two pages must look different");
        let response = rendered.expect("the render must succeed").response;
        assert_eq!(
            rendered_route(&response).0,
            "/one",
            "{test_name}: the navigation comes after the read, so the HTML is /one's"
        );
        let screenshot = response.screenshot.expect("the render must take a screenshot");
        let shows = if screenshot == one {
            "/one"
        } else if screenshot == two {
            "/two"
        } else {
            "neither page"
        };
        assert_eq!(
            shows, "/one",
            "{test_name}: the HTML is /one's, so the screenshot must be of /one too"
        );
    }
}
