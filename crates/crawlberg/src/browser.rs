//! Headless Chrome/CDP browser fallback for fetching JavaScript-rendered pages.
//!
//! This module is only compiled when the `browser` feature is enabled.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::Duration;

use chromiumoxide::browser::Browser;
use chromiumoxide::cdp::browser_protocol::target::TargetId;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tracing::Instrument as _;

use self::launch::{Launched, UserDataDir, launch_or_connect};
use self::navigation::page_fetch;
use crate::browser_pool::{
    BrowserPool, ExternalTabCleanup, HandlerEnd, kill_browser, release_browser, spawn_watched_handler,
};
use crate::error::CrawlError;
use crate::http::HttpResponse;
use crate::net::egress::Egress;
use crate::net::ssrf::validate_url;
use crate::ssrf_intercept::{BrowserFirewall, BrowserOrigin, PageContext, Watch};
use crate::telemetry::attributes::{CRAWL_BROWSER_BACKEND, CRAWL_BROWSER_SESSION_ID, CRAWL_PAGES_RENDERED};
use crate::telemetry::metrics::registry;
#[cfg(feature = "browser-native")]
use crate::types::CookieInfo;
use crate::types::{BrowserBackend, BrowserCookie, CrawlConfig};

mod cookies;
mod launch;
mod navigation;
mod user_agent;
mod virtual_scroll;

pub(crate) use self::cookies::{CrawlCookies, cookies_from_http_store_for_url, sync_http_store_delta};

/// ~keep A cancelled caller leaves its supervised launch running to completion. This global cap
/// ~keep deliberately applies backpressure across profile-lock waits, launches and endpoint
/// ~keep connects so repeated cancellations cannot accumulate unbounded detached work.
const MAX_SUPERVISED_LAUNCHES: usize = 4;
static ONE_SHOT_LAUNCH_GATE: std::sync::LazyLock<Arc<Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(Semaphore::new(MAX_SUPERVISED_LAUNCHES)));

#[cfg(test)]
struct CompletedLaunchHook {
    marker: String,
    completed: tokio::sync::oneshot::Sender<Result<std::path::PathBuf, String>>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
static COMPLETED_LAUNCH_HOOK: std::sync::LazyLock<std::sync::Mutex<Option<CompletedLaunchHook>>> =
    std::sync::LazyLock::new(Default::default);

#[cfg(test)]
struct PendingClaimHook {
    marker: String,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
static PENDING_CLAIM_HOOK: std::sync::LazyLock<std::sync::Mutex<Option<PendingClaimHook>>> =
    std::sync::LazyLock::new(Default::default);

#[cfg(test)]
type CompletedLaunchNotification = (
    tokio::sync::oneshot::Sender<Result<std::path::PathBuf, String>>,
    Result<std::path::PathBuf, String>,
);

#[cfg(test)]
fn prepare_completed_launch_notification(
    config: &CrawlConfig,
    launched: &Result<Launched, CrawlError>,
) -> Option<CompletedLaunchNotification> {
    let hook = {
        let mut slot = COMPLETED_LAUNCH_HOOK.lock().unwrap_or_else(|error| error.into_inner());
        match slot.as_ref() {
            Some(hook) if config.browser.chrome_args.iter().any(|arg| arg == &hook.marker) => slot.take(),
            _ => None,
        }
    };
    let hook = hook?;
    let completed = match launched {
        Ok((_, _, Some(UserDataDir::Scratch(profile)), _, _)) => Ok(profile.path().to_path_buf()),
        Ok(_) => Err("the supervised test launch did not create a scratch profile".to_owned()),
        Err(error) => Err(error.to_string()),
    };
    let CompletedLaunchHook {
        marker,
        completed: completed_tx,
        release,
    } = hook;
    *PENDING_CLAIM_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = Some(PendingClaimHook { marker, release });
    Some((completed_tx, completed))
}

#[cfg(test)]
async fn hold_before_claim(config: &CrawlConfig) {
    let hook = {
        let mut slot = PENDING_CLAIM_HOOK.lock().unwrap_or_else(|error| error.into_inner());
        match slot.as_ref() {
            Some(hook) if config.browser.chrome_args.iter().any(|arg| arg == &hook.marker) => slot.take(),
            _ => None,
        }
    };
    if let Some(hook) = hook {
        let _ = hook.release.await;
    }
}

/// Process-wide monotonic session counter for `crawl.browser.session_id`.
static BROWSER_SESSION_COUNTER: AtomicU64 = AtomicU64::new(1);

/// A page a browser backend fetched, and the redirects it followed to reach it.
pub(crate) struct BrowserPage {
    pub(crate) response: HttpResponse,
    /// Redirects the browser followed within `max_redirects`: HTTP redirects, and the
    /// navigations the page started (a meta refresh or a script), one each.
    pub(crate) redirects: usize,
    /// Whether the navigation that received the response followed an HTTP redirect to it. For a
    /// page that navigated itself after the load, that is the late navigation, not the seed.
    pub(crate) redirected: bool,
    /// The URLs the SSRF policy refused for requests the page sent, credential-redacted.
    pub(crate) refused: Vec<String>,
    /// Cookies in Chromium's jar after seeding prior cookies, before navigation.
    pub(crate) baseline_cookies: Vec<BrowserCookie>,
    /// Cookies in Chromium's jar after this page finished rendering. ~keep
    pub(crate) cookies: Vec<BrowserCookie>,
    /// New or changed cookies scoped to this navigation, excluding its initial store. ~keep
    pub(crate) result_cookies: Vec<crate::types::CookieInfo>,
    /// Whether the body of `response` is text the backend decoded, or the bytes of a response
    /// the navigation stopped on.
    pub(crate) text: crate::tower::BodyText,
    /// Why `response` is only part of the page: the browser timed out before it finished loading.
    pub(crate) partial: Option<String>,
}

/// The engine's browsers that a fetch runs on.
#[derive(Clone, Copy)]
pub(crate) struct BrowserHandles<'a> {
    /// The engine's pool: the pool the caller gave, else the one the engine owns.
    pub(crate) pool: Option<&'a BrowserPool>,
    /// The executor of the native backend.
    #[cfg(feature = "browser-native")]
    pub(crate) native_executor: Option<&'a crawlberg_browser::adapter::NativeBrowserExecutor>,
}

/// Fetch a URL using a headless Chrome browser via CDP.
///
/// With a pool in `browsers`, acquires a page from it, uses it, and returns it on completion.
/// Otherwise launches a one-shot browser instance and tears it down afterwards.
///
/// Returns the rendered page, in the `HttpResponse` shape the scrape pipeline reads, and
/// the redirects the browser followed to reach it. The page's status is handled the way
/// HTTP mode handles it: a 404 or 500 page is the error the HTTP fetch returns.
///
/// With `crawl_cookies`, a Chrome page starts with the cookies of its crawl in place of
/// `prior_cookies`, and the crawl gets what the page changed, whatever status the page has.
pub(crate) async fn browser_fetch(
    url: &str,
    config: &CrawlConfig,
    browsers: BrowserHandles<'_>,
    prior_cookies: Option<&[BrowserCookie]>,
    crawl_cookies: Option<&CrawlCookies>,
    want_screenshot: bool,
    rate_limiter: &dyn crate::traits::RateLimiter,
) -> Result<BrowserPage, CrawlError> {
    retry_browser_fetch(url, config, rate_limiter, |deadline| {
        Box::pin(browser_fetch_once(
            url,
            config,
            browsers,
            prior_cookies,
            crawl_cookies,
            want_screenshot,
            deadline,
        ))
    })
    .await
}

// ~keep Erase each attempt future: downstream Send proofs otherwise exceed Rust's recursion limit.
async fn retry_browser_fetch<'a, T, F>(
    url: &str,
    config: &CrawlConfig,
    rate_limiter: &dyn crate::traits::RateLimiter,
    mut fetch: F,
) -> Result<T, CrawlError>
where
    F: FnMut(
        tokio::time::Instant,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, CrawlError>> + Send + 'a>>,
{
    let overall_timeout = config.browser.overall_timeout;
    let mut deadline = tokio::time::Instant::now() + overall_timeout;
    for attempt in 0..=config.retry_count {
        if tokio::time::Instant::now() >= deadline {
            return Err(overall_deadline_error(overall_timeout));
        }
        if let Some(domain) = url::Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
        {
            // ~keep Host pacing consumes neither browser capacity nor the retry budget.
            let wait_started = tokio::time::Instant::now();
            rate_limiter.acquire(&domain).await?;
            deadline += wait_started.elapsed();
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(overall_deadline_error(overall_timeout));
        }
        match fetch(deadline).await {
            Err(error) if attempt < config.retry_count && browser_error_is_retryable(&error, config) => {
                let Some(delay) = crate::http::retry_delay_ms(
                    &error,
                    u32::try_from(attempt).unwrap_or(u32::MAX),
                    config.retry_initial_delay_ms,
                    config.retry_max_delay_ms,
                ) else {
                    return Err(error);
                };
                tracing::debug!(attempt, delay_ms = delay, "retrying browser fetch");
                if tokio::time::timeout_at(deadline, tokio::time::sleep(Duration::from_millis(delay)))
                    .await
                    .is_err()
                {
                    return Err(overall_deadline_error(overall_timeout));
                }
            }
            outcome => return outcome,
        }
    }
    Err(CrawlError::other("browser retry exhausted"))
}

use crate::error::BrowserConnectionClosed;

fn browser_error_is_retryable(error: &CrawlError, config: &CrawlConfig) -> bool {
    crate::http::should_retry_error(error, &config.retry_codes) || error.browser_connection_closed()
}

async fn browser_fetch_once(
    url: &str,
    config: &CrawlConfig,
    browsers: BrowserHandles<'_>,
    prior_cookies: Option<&[BrowserCookie]>,
    crawl_cookies: Option<&CrawlCookies>,
    want_screenshot: bool,
    deadline: tokio::time::Instant,
) -> Result<BrowserPage, CrawlError> {
    let page = match config.browser.backend {
        BrowserBackend::Chromiumoxide => {
            let given = crawl_cookies.map(CrawlCookies::given);
            let prior_cookies = given.as_deref().or(prior_cookies);
            let page =
                chromiumoxide_fetch(url, config, prior_cookies, browsers.pool, want_screenshot, deadline).await?;
            if let (Some(crawl_cookies), Some(given)) = (crawl_cookies, &given) {
                crawl_cookies.absorb(given, &page.cookies);
                if let Some(store) = &config.cookie_store {
                    crawl_cookies.sync_http_store(given, store);
                }
            }
            page
        }
        BrowserBackend::Native => {
            // ~keep Screenshot capture is implemented only for the chromiumoxide fetch path
            // ~keep (`page_fetch`, in `browser/navigation.rs`); the native backend lives in the
            // ~keep off-limits `crawlberg-browser` crate. Warn instead of silently dropping the
            // ~keep request, matching the rest of `capture_screenshot`'s contract.
            if config.capture_screenshot {
                tracing::warn!(
                    "capture_screenshot is not supported by BrowserBackend::Native; \
                     no screenshot will be captured for this fetch"
                );
            }
            #[cfg(feature = "browser-native")]
            let (response, refused, redirects, charset) = tokio::time::timeout_at(
                deadline,
                native_fetch(url, config, prior_cookies, browsers.native_executor),
            )
            .await
            .unwrap_or_else(|_| Err(overall_deadline_error(config.browser.overall_timeout)))?;
            #[cfg(not(feature = "browser-native"))]
            let (response, refused, redirects, charset) =
                tokio::time::timeout_at(deadline, native_fetch(url, config, prior_cookies))
                    .await
                    .unwrap_or_else(|_| Err(overall_deadline_error(config.browser.overall_timeout)))?;
            BrowserPage {
                redirected: response.final_url != url,
                response,
                refused,
                redirects,
                baseline_cookies: Vec::new(),
                cookies: Vec::new(),
                result_cookies: Vec::new(),
                // ~keep The native backend decoded the document, with the character set it reports.
                text: crate::tower::BodyText::Decoded { charset },
                partial: None,
            }
        }
    };
    Ok(BrowserPage {
        response: crate::http::rendered_status_outcome(page.response, page.redirected, config)?,
        redirects: page.redirects,
        redirected: page.redirected,
        refused: page.refused,
        baseline_cookies: page.baseline_cookies,
        cookies: page.cookies,
        result_cookies: page.result_cookies,
        text: page.text,
        partial: page.partial,
    })
}

async fn chromiumoxide_fetch(
    url: &str,
    config: &CrawlConfig,
    prior_cookies: Option<&[BrowserCookie]>,
    pool: Option<&BrowserPool>,
    want_screenshot: bool,
    deadline: tokio::time::Instant,
) -> Result<BrowserPage, CrawlError> {
    let session_id = BROWSER_SESSION_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
    let session_id_str = session_id.to_string();

    let span = tracing::info_span!(
        "crawl.browser.session",
        { CRAWL_BROWSER_BACKEND } = "chromiumoxide",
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

    chromiumoxide_fetch_inner(url, config, prior_cookies, pool, want_screenshot, deadline)
        .instrument(span)
        .await
}

async fn chromiumoxide_fetch_inner(
    url: &str,
    config: &CrawlConfig,
    prior_cookies: Option<&[BrowserCookie]>,
    pool: Option<&BrowserPool>,
    want_screenshot: bool,
    deadline: tokio::time::Instant,
) -> Result<BrowserPage, CrawlError> {
    let target = url::Url::parse(url).map_err(|e| CrawlError::ssrf_violation(url, format!("invalid URL: {e}")))?;
    tokio::time::timeout_at(deadline, validate_url(&target, &config.ssrf))
        .await
        .map_err(|_| overall_deadline_error(config.browser.overall_timeout))?
        .map_err(|e| CrawlError::ssrf_violation(url, e.to_string()))?;

    match pool {
        Some(pool) => pooled_fetch(url, config, prior_cookies, pool, want_screenshot, deadline).await,
        None => one_shot_fetch(url, config, prior_cookies, want_screenshot, deadline).await,
    }
}

/// Build the error returned when a browser fetch does not complete within
/// `BrowserConfig::overall_timeout`.
fn overall_deadline_error(overall_timeout: Duration) -> CrawlError {
    CrawlError::browser_timeout(format!(
        "browser fetch exceeded the overall deadline of {overall_timeout:?}"
    ))
}

/// Fetch using a page borrowed from a shared [`BrowserPool`], returning the page
/// to the session pool on success when session affinity is enabled.
///
/// Acquisition, setup and rendering share the fetch deadline, after its domain turn is granted.
/// Page release runs on every path, including timeouts, within `BrowserConfig::shutdown_timeout`.
async fn pooled_fetch(
    url: &str,
    config: &CrawlConfig,
    prior_cookies: Option<&[BrowserCookie]>,
    pool: &BrowserPool,
    want_screenshot: bool,
    deadline: tokio::time::Instant,
) -> Result<BrowserPage, CrawlError> {
    let overall_timeout = config.browser.overall_timeout;

    if !pool.uses_launch_options(&config.browser) {
        let reason = if config.browser.endpoint.is_some() {
            "connecting to an external browser.endpoint, whose Chrome process is launched externally"
        } else {
            "a shared browser_pool is configured; the pool launches Chrome from its own BrowserPoolConfig"
        };
        crate::types::warn_ignored_launch_options(&config.browser, reason);
    }
    if config.browser_profile.is_some() {
        // ~keep Pool browsers launch once, ahead of any per-crawl CrawlConfig; a
        // ~keep profile named later cannot retroactively change that process's
        // ~keep --user-data-dir, so surface it instead of a silent no-op.
        tracing::warn!(
            profile = config.browser_profile.as_deref().unwrap_or_default(),
            "browser_profile is ignored when a shared browser_pool is configured; \
             profiles only apply to per-crawl (non-pooled) browser launches"
        );
    }

    let (page, permit, acquired_watch, handler_end) =
        match tokio::time::timeout_at(deadline, acquire_pooled_page(url, config, pool)).await {
            Ok(acquired) => acquired?,
            Err(_) => return Err(overall_deadline_error(overall_timeout)),
        };

    // ~keep The deadline is applied to each stage here rather than by wrapping this whole
    // ~keep function in `tokio::time::timeout` at the call site. Wrapping dropped this future
    // ~keep the instant the deadline expired, which skipped the `release_pooled_page` below;
    // ~keep `chromiumoxide::Page` has no closing `Drop`, so every pooled fetch that hit its
    // ~keep overall deadline left its CDP target open in the shared browser for the rest of the
    // ~keep process's life. xberg-io/crawlberg#179.
    let watched = match acquired_watch {
        Some(watch) => Ok(watch),
        None => match tokio::time::timeout_at(deadline, watch_pooled_page(pool, &page, config)).await {
            Ok(watched) => watched,
            Err(_) => Err(overall_deadline_error(overall_timeout)),
        },
    };
    let watch = match watched {
        Ok(watch) => watch,
        Err(error) => {
            let _ = tokio::time::timeout(config.browser.shutdown_timeout, page.close()).await;
            drop(permit);
            return Err(match handler_end.as_ref() {
                Some(end) => connection_closed_error(error, end),
                None => error,
            });
        }
    };
    let result = page_fetch(url, config, &page, &watch, prior_cookies, want_screenshot, deadline).await;

    let result = result.map_err(|error| match handler_end.as_ref() {
        Some(end) => connection_closed_error(error, end),
        None => error,
    });
    let reusable = result.is_ok() && watch.page_reusable();
    release_pooled_page(url, config, page, watch, permit, handler_end, reusable).await;

    result
}

/// Take a page and its semaphore permit for this fetch, reusing a parked session-affinity
/// page when one exists for this URL.
///
/// ~keep The page and its permit are returned as a pair for the caller to hold across
/// ~keep `page_fetch`: letting a `PooledPage` guard drop as the tail expression of the
/// ~keep acquisition released the semaphore permit AND spawned a `Target.closeTarget` race
/// ~keep against the navigation that was about to start on the very same CDP target.
async fn acquire_pooled_page(
    url: &str,
    config: &CrawlConfig,
    pool: &BrowserPool,
) -> Result<
    (
        chromiumoxide::Page,
        Option<OwnedSemaphorePermit>,
        Option<Watch>,
        Option<HandlerEnd>,
    ),
    CrawlError,
> {
    let proxy = crate::proxy::chrome_proxy_for(config)?;
    if config.browser.session_affinity
        && let Some(session_pool) = config.browser_session_pool.as_deref()
    {
        let session_key = session_key(url, proxy.as_ref())?;

        if let Some((page, permit, handler_end)) = session_pool
            .acquire_with_policy(&session_key, &config.ssrf, config.danger_accept_invalid_certs)
            .await
        {
            if !handler_end.as_ref().is_some_and(HandlerEnd::has_ended) {
                return Ok((page, permit, None, handler_end));
            }
            drop(page);
            drop(permit);
        }
    }

    let (page, watch, permit, handler_end) = pool.acquire_page_through(proxy.as_ref(), config).await?.into_parts();
    Ok((page, permit, Some(watch), Some(handler_end)))
}

/// The session-affinity key of a page for `url` opened through `proxy`.
///
/// ~keep Keyed on the proxy the page's browser context uses, so a parked page is never handed
/// ~keep to a crawl with a different proxy.
fn session_key(
    url: &str,
    proxy: Option<&crate::proxy::ChromeProxy>,
) -> Result<crate::browser_session_pool::SessionKey, CrawlError> {
    crate::browser_session_pool::SessionKey::from_url(url, proxy.map(|p| p.server.as_str()))
}

/// Put a pooled page under its browser's SSRF check.
async fn watch_pooled_page(
    pool: &BrowserPool,
    page: &chromiumoxide::Page,
    config: &CrawlConfig,
) -> Result<Watch, CrawlError> {
    pool.firewall().await?.watch(page, config, config.max_redirects).await
}

/// Park `page` for reuse when session affinity wants it and the page is `reusable` (the fetch
/// succeeded and a new navigation can start on the page), otherwise close its CDP target and
/// release the permit. Either way its watch ends: parking closes the popups it opened, closing
/// closes them and the page.
///
/// ~keep This runs on the overall-deadline path too, which is the whole reason `pooled_fetch`
/// ~keep bounds its stages individually, so the close here must itself be bounded: an
/// ~keep unbounded close against a browser already wedged enough to blow the overall deadline
/// ~keep would reintroduce exactly the hang that deadline exists to cut short.
async fn release_pooled_page(
    url: &str,
    config: &CrawlConfig,
    page: chromiumoxide::Page,
    watch: Watch,
    permit: Option<OwnedSemaphorePermit>,
    handler_end: Option<HandlerEnd>,
    reusable: bool,
) {
    if config.browser.session_affinity
        && reusable
        && let Ok(proxy) = crate::proxy::chrome_proxy_for(config)
        && let Ok(session_key) = session_key(url, proxy.as_ref())
        && let Some(session_pool) = config.browser_session_pool.as_deref()
        && navigation::clear_blocked_urls(&page, config).await
    {
        tracing::debug!("parking a pooled browser page for session reuse");
        watch.park().await;
        session_pool
            .insert_with_policy(
                session_key,
                &config.ssrf,
                config.danger_accept_invalid_certs,
                page,
                permit,
                handler_end,
            )
            .await;
        return;
    }

    let shutdown_timeout = config.browser.shutdown_timeout;
    tracing::debug!(reusable, "releasing a pooled browser page");
    drop(page);
    if tokio::time::timeout(shutdown_timeout, watch.close()).await.is_err() {
        tracing::warn!(
            timeout_secs = shutdown_timeout.as_secs_f64(),
            "a pooled page did not close before the shutdown timeout; its CDP target is left to Chrome"
        );
    }
    drop(permit);
}

struct UnclaimedLaunch {
    launched: Option<Launched>,
    shutdown_timeout: Duration,
}

impl UnclaimedLaunch {
    fn new(launched: Launched, shutdown_timeout: Duration) -> Self {
        Self {
            launched: Some(launched),
            shutdown_timeout,
        }
    }

    fn claim(mut self) -> Launched {
        self.launched.take().expect("an unclaimed launch is taken only once")
    }
}

impl Drop for UnclaimedLaunch {
    fn drop(&mut self) {
        let Some(launched) = self.launched.take() else {
            return;
        };
        let shutdown_timeout = self.shutdown_timeout;
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => drop(handle.spawn(teardown_unclaimed_launch(launched, shutdown_timeout))),
            Err(_) => tracing::warn!(
                "an unclaimed one-shot browser launch dropped outside its Tokio runtime; runtime shutdown cleanup is unchanged"
            ),
        }
    }
}

/// ~keep Supervise ordinary future cancellation while the Tokio runtime remains active. Runtime
/// ~keep shutdown still cancels runtime-owned tasks and is outside this ownership boundary.
async fn launch_one_shot(config: &CrawlConfig) -> Result<Launched, CrawlError> {
    let launch_permit = Arc::clone(&ONE_SHOT_LAUNCH_GATE)
        .acquire_owned()
        .await
        .map_err(|error| CrawlError::browser_error(format!("browser launch capacity closed: {error}")))?;
    let config = config.clone();
    #[cfg(test)]
    let claim_config = config.clone();
    let shutdown_timeout = config.browser.shutdown_timeout;
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let launched = launch_or_connect(&config).await;
        #[cfg(test)]
        let completed_notification = prepare_completed_launch_notification(&config, &launched);
        let guarded = launched.map(|launched| UnclaimedLaunch::new(launched, shutdown_timeout));
        let send_succeeded = result_tx.send(guarded).is_ok();
        #[cfg(test)]
        if send_succeeded && let Some((completed_tx, completed)) = completed_notification {
            let _ = completed_tx.send(completed);
        }
        #[cfg(not(test))]
        let _ = send_succeeded;
        drop(launch_permit);
    });
    let received = result_rx
        .await
        .map_err(|error| CrawlError::browser_error(format!("browser launch task ended without a result: {error}")))?;
    #[cfg(test)]
    hold_before_claim(&claim_config).await;
    let guarded = received?;
    Ok(guarded.claim())
}

async fn teardown_unclaimed_launch(
    (browser, handler, data_dir, egress, profile_hold): Launched,
    shutdown_timeout: Duration,
) {
    let handler_handle = spawn_watched_handler(handler).0;
    match data_dir {
        Some(UserDataDir::Scratch(profile)) => {
            let path = profile.path().to_path_buf();
            kill_browser(browser, handler_handle, path, shutdown_timeout).await;
            drop(profile);
        }
        profile => {
            release_browser(browser, handler_handle, ExternalTabCleanup::default(), shutdown_timeout).await;
            drop(profile);
        }
    }
    drop(egress);
    drop(profile_hold);
}

/// Launch (or connect to) a browser for this single fetch and tear it down again.
///
/// Launch, page creation and rendering share the fetch deadline. The domain turn is granted
/// before launching or acquiring a page. Shutdown runs
/// afterward in the background: a completed page result is returned to the
/// caller without waiting for a Chrome process that refuses to exit. A browser
/// closed normally gets `BrowserConfig::shutdown_timeout` to exit before it is
/// killed. A browser launched with a throwaway profile is killed at once, and
/// the wait for its processes to go gets what is left of that timeout. Ending
/// those processes and removing the profile are not bounded by it.
///
/// Teardown is owned by [`OneShotSession`]'s `Drop`, so a caller that drops this future while
/// the fetch runs gets the same teardown as a fetch that ran to completion.
async fn one_shot_fetch(
    url: &str,
    config: &CrawlConfig,
    prior_cookies: Option<&[BrowserCookie]>,
    want_screenshot: bool,
    deadline: tokio::time::Instant,
) -> Result<BrowserPage, CrawlError> {
    let overall_timeout = config.browser.overall_timeout;
    let _ = crate::net::egress::socket_policy(
        &config.ssrf,
        config.browser.endpoint.as_deref(),
        &std::sync::Once::new(),
    )?;

    let launched = match tokio::time::timeout_at(deadline, launch_one_shot(config)).await {
        Ok(Ok(launched)) => launched,
        Ok(Err(error)) => return Err(error),
        Err(_) => return Err(overall_deadline_error(overall_timeout)),
    };
    fetch_launched(launched, deadline, url, config, prior_cookies, want_screenshot).await
}

/// Fetch `url` in a browser [`launch_or_connect`] returned, before `deadline`, then tear the
/// browser down.
async fn fetch_launched(
    (browser, handler, data_dir, egress, profile_hold): Launched,
    deadline: tokio::time::Instant,
    url: &str,
    config: &CrawlConfig,
    prior_cookies: Option<&[BrowserCookie]>,
    want_screenshot: bool,
) -> Result<BrowserPage, CrawlError> {
    let overall_timeout = config.browser.overall_timeout;
    let (handler_handle, handler_end) = spawn_watched_handler(handler);
    let origin = BrowserOrigin::of_session(
        config.browser.endpoint.as_deref(),
        matches!(data_dir, Some(UserDataDir::Scratch(_))),
    );
    let mut session = OneShotSession {
        browser: Some(Arc::new(browser)),
        firewall: None,
        open_tab: None,
        handler_handle: Some(handler_handle),
        data_dir,
        egress,
        profile_hold,
        shutdown_timeout: config.browser.shutdown_timeout,
        origin,
    };

    let fetch_outcome: Result<BrowserPage, CrawlError> = async {
        let (page, watch) = tokio::time::timeout_at(deadline, session.open_watched_page(config))
            .await
            .unwrap_or_else(|_| Err(overall_deadline_error(overall_timeout)))?;
        let result = page_fetch(url, config, &page, &watch, prior_cookies, want_screenshot, deadline).await;
        let shutdown_timeout = config.browser.shutdown_timeout;
        if tokio::time::timeout(shutdown_timeout, watch.close()).await.is_err() {
            tracing::warn!(
                timeout_secs = shutdown_timeout.as_secs_f64(),
                "a one-shot page did not close before the shutdown timeout; it goes with its browser"
            );
        }
        let mut result = result?;
        crate::net::egress::add_refused(&mut result.refused, session.egress_refused().await);
        Ok(result)
    }
    .await;

    // ~keep `session` is dropped as this function returns, after the result below is computed,
    // ~keep and its `Drop` spawns the teardown rather than awaiting it: a Chrome process stuck
    // ~keep behind a blocking OS dialog (the originally reported case: a macOS keychain prompt)
    // ~keep must not hold up delivery of a result that was already computed. `release_browser`
    // ~keep gives Chrome `shutdown_timeout` to close and then force-kills a launched one.
    // ~keep `kill_browser` gives its wait for the Chrome family what is left of that timeout;
    // ~keep collecting and killing the family, reaping the main process and removing the profile
    // ~keep end on their own but are not bounded by it (a reap of 6.6 s and a removal of 11.9 s
    // ~keep at loads of 720 to 1064). So that background task always finishes, later than
    // ~keep `shutdown_timeout` on a busy host.
    fetch_outcome.map_err(|error| connection_closed_error(error, &handler_end))
}

/// `error`, saying that the browser's CDP connection closed when that is why the fetch failed.
///
/// ~keep A command that waits when the handler ends fails with chromiumoxide's channel error
/// ~keep ("oneshot canceled", "send failed because receiver is gone"), which names no cause. The
/// ~keep handler's end is set before any command fails for it, so it is read here without a race.
fn connection_closed_error(error: CrawlError, handler_end: &HandlerEnd) -> CrawlError {
    match error {
        CrawlError::BrowserError { message, source } if handler_end.has_ended() => {
            let message = match handler_end.cause() {
                Some(cause) => format!("the browser's CDP connection closed ({cause}): {message}"),
                None => format!("the browser's CDP connection closed: {message}"),
            };
            CrawlError::browser_error_with_source(message, BrowserConnectionClosed { source })
        }
        other => other,
    }
}

/// Everything one [`one_shot_fetch`] has to tear down, owned by a single value whose `Drop`
/// runs that teardown.
///
/// ~keep Teardown used to be straight-line code after the fetch, reached only once the fetch
/// ~keep had finished, so a caller that dropped the future while it ran got none of it: the CDP
/// ~keep connection to a `browser.endpoint` Chrome stayed open with the tab crawlberg had
/// ~keep opened, and a launched Chrome's `--user-data-dir` was left on disk
/// ~keep (xberg-io/crawlberg#131). Owning it in a value makes cancellation and completion the
/// ~keep same path by construction, instead of two blocks that have to be kept in step by hand.
struct OneShotSession {
    browser: Option<Arc<Browser>>,
    /// The SSRF check of the browser. It holds the other reference to `browser` until it is
    /// stopped.
    firewall: Option<BrowserFirewall>,
    /// The tab this fetch opened, recorded as soon as it exists so teardown can close it in a
    /// caller's Chrome even when the fetch never reaches its own cleanup.
    open_tab: Option<TargetId>,
    handler_handle: Option<JoinHandle<()>>,
    data_dir: Option<UserDataDir>,
    /// The SSRF proxy a `browser_profile` Chrome was launched through. It stops after the
    /// browser, so a late connection meets a refusal, never a closed port.
    egress: Option<crate::net::egress::Egress>,
    /// The hold on a saved `browser_profile`, released only once teardown has reaped Chrome.
    profile_hold: Option<launch::ProfileHold>,
    shutdown_timeout: Duration,
    origin: BrowserOrigin,
}

impl OneShotSession {
    /// Start the browser's SSRF check, open this fetch's tab, recording it for teardown, and
    /// hand back a handle to it with its watch. With `browser.endpoint`, the tab opens in a
    /// browser context made with the crawl's proxy.
    async fn open_watched_page(&mut self, config: &CrawlConfig) -> Result<(chromiumoxide::Page, Watch), CrawlError> {
        let browser = self.browser.as_ref().expect("browser is taken only by Drop");
        let sockets = crate::net::egress::socket_policy(
            &config.ssrf,
            config.browser.endpoint.as_deref(),
            &std::sync::Once::new(),
        )?;
        let handler_abort = self
            .handler_handle
            .as_ref()
            .expect("the handler is taken only by Drop")
            .abort_handle();
        let firewall =
            BrowserFirewall::start_supervised(Arc::clone(browser), self.origin, PageContext::of(config), handler_abort)
                .await?;
        let firewall = self.firewall.insert(firewall);
        // ~keep A launched Chrome has the proxy from `--proxy-server`; a connected one never got
        // ~keep that flag, so there the page's own browser context is made with the proxy. Under
        // ~keep Under IP-level SSRF denial the context goes through the SSRF proxy, which leaves through it.
        let proxy = if config.browser.endpoint.is_some() || config.ssrf.enforces_ip_denials() {
            crate::proxy::chrome_proxy_for(config)?
        } else {
            None
        };
        let page = firewall
            .handle()
            .new_page_with_policy(
                proxy.as_ref(),
                sockets,
                &config.ssrf,
                config.danger_accept_invalid_certs,
            )
            .await?;
        self.open_tab = Some(page.target_id().clone());
        let watch = firewall.handle().watch(&page, config, config.max_redirects).await?;
        Ok((page, watch))
    }

    /// Every `host:port` the SSRF proxies of this session refused. The session has one page,
    /// so each is that page's.
    async fn egress_refused(&self) -> Vec<String> {
        let mut refused = self.egress.as_ref().map(Egress::refused).unwrap_or_default();
        if let Some(ref firewall) = self.firewall {
            refused.extend(firewall.handle().egress_refused().await);
        }
        refused
    }
}

impl Drop for OneShotSession {
    // ~keep `tokio::spawn` panics when no runtime is active on the current thread, and these
    // ~keep futures cross an FFI boundary into host GC/finalizer threads, so an unguarded spawn
    // ~keep here turns a late drop into a panic that aborts the embedding process -- the same
    // ~keep reasoning as `PooledPage`'s Drop in browser_pool.rs.
    fn drop(&mut self) {
        let (Some(browser), Some(handler_handle)) = (self.browser.take(), self.handler_handle.take()) else {
            return;
        };
        let cleanup = ExternalTabCleanup {
            open_tab: self.open_tab.take(),
            ..ExternalTabCleanup::default()
        };
        let firewall = self.firewall.take();
        let data_dir = self.data_dir.take();
        let egress = self.egress.take();
        let profile_hold = self.profile_hold.take();
        let shutdown_timeout = self.shutdown_timeout;
        let origin = self.origin;

        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                // ~keep The task owns `data_dir`, so a runtime that shuts down before the task
                // ~keep finishes still removes a scratch directory when it drops the task.
                handle.spawn(async move {
                    if let Some(firewall) = firewall {
                        firewall.stop().await;
                    }
                    // ~keep The stopped firewall held the only other reference, so this is the
                    // ~keep browser itself. One launched with a throwaway profile is killed with
                    // ~keep interception still on, as `interact` does (xberg-io/crawlberg#468).
                    match (Arc::into_inner(browser), data_dir) {
                        (Some(browser), Some(UserDataDir::Scratch(profile))) if origin == BrowserOrigin::Killed => {
                            kill_browser(browser, handler_handle, profile.path().to_path_buf(), shutdown_timeout).await;
                        }
                        (browser, profile) => {
                            match browser {
                                Some(browser) => {
                                    release_browser(browser, handler_handle, cleanup, shutdown_timeout).await
                                }
                                None => handler_handle.abort(),
                            }
                            drop(profile);
                        }
                    }
                    drop(egress);
                    // ~keep `release_browser` returns once Chrome has exited and been reaped, or
                    // ~keep been killed and reaped after `shutdown_timeout`, and `kill_browser` once
                    // ~keep every process of that Chrome is gone or the timeout has passed; only
                    // ~keep then may the next session on the profile start.
                    drop(profile_hold);
                });
            }
            Err(_) => {
                tracing::warn!(
                    "dropping a one-shot browser session outside a Tokio runtime; a launched Chrome \
                     is killed without closing, a tab opened in a connected Chrome stays open, and \
                     the profile directory is removed on a background thread"
                );
            }
        }
    }
}

#[cfg(feature = "browser-native")]
async fn native_fetch(
    url: &str,
    config: &CrawlConfig,
    prior_cookies: Option<&[BrowserCookie]>,
    native_executor: Option<&crawlberg_browser::adapter::NativeBrowserExecutor>,
) -> Result<(HttpResponse, Vec<String>, usize, Option<String>), CrawlError> {
    let native_executor = native_executor.ok_or_else(|| {
        CrawlError::browser_error("native browser executor is not available for BrowserBackend::Native")
    })?;
    let prior_cookies: Option<Vec<CookieInfo>> = prior_cookies.map(|cookies| {
        cookies
            .iter()
            .map(|cookie| CookieInfo {
                name: cookie.params.name.clone(),
                value: cookie.params.value.clone(),
                domain: cookie.params.domain.clone(),
                path: cookie.params.path.clone(),
            })
            .collect()
    });
    crate::native_browser::native_browser_fetch(url, config, prior_cookies.as_deref(), native_executor).await
}

#[cfg(not(feature = "browser-native"))]
async fn native_fetch(
    _url: &str,
    _config: &CrawlConfig,
    _prior_cookies: Option<&[BrowserCookie]>,
) -> Result<(HttpResponse, Vec<String>, usize, Option<String>), CrawlError> {
    Err(CrawlError::invalid_config(
        "browser.backend = native requires the browser-native feature",
    ))
}

#[cfg(all(test, feature = "browser-native"))]
mod tests {
    use std::time::Duration;

    use crawlberg_browser::adapter::{NativeBrowserExecutor, NativeBrowserExecutorConfig};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{BrowserHandles, BrowserPage, browser_fetch};
    use crate::error::CrawlError;
    use crate::types::{BrowserBackend, BrowserConfig, BrowserMode, CrawlConfig};

    async fn native_fetch_route(
        site: &MockServer,
        route: &str,
        executor: &NativeBrowserExecutor,
        soft_http_errors: bool,
    ) -> Result<BrowserPage, CrawlError> {
        let config = CrawlConfig {
            soft_http_errors,
            browser: BrowserConfig {
                backend: BrowserBackend::Native,
                mode: BrowserMode::Always,
                timeout: Duration::from_secs(10),
                ..BrowserConfig::default()
            },
            ..CrawlConfig::builder().allow_private_networks(true).build()
        };
        browser_fetch(
            &format!("{}{route}", site.uri()),
            &config,
            BrowserHandles {
                pool: None,
                native_executor: Some(executor),
            },
            None,
            None,
            false,
            &crate::defaults::NoopRateLimiter,
        )
        .await
    }

    #[tokio::test]
    async fn a_native_fetch_requires_soft_errors_for_direct_and_redirected_404_pages() {
        let site = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/missing"))
            .respond_with(ResponseTemplate::new(404).set_body_raw("<html><body>gone</body></html>", "text/html"))
            .mount(&site)
            .await;
        Mock::given(method("GET"))
            .and(path("/moved"))
            .respond_with(ResponseTemplate::new(302).append_header("location", "/missing"))
            .mount(&site)
            .await;
        let executor = NativeBrowserExecutor::new(NativeBrowserExecutorConfig::with_workers(1))
            .expect("single-worker executor should start");
        for soft_http_errors in [false, true] {
            for route in ["/moved", "/missing"] {
                let fetched = native_fetch_route(&site, route, &executor, soft_http_errors).await;
                if soft_http_errors {
                    let page = fetched.expect("soft errors preserve a 404 response");
                    assert_eq!(page.response.status, 404);
                    assert!(page.response.body.contains("gone"), "{}", page.response.body);
                    assert_eq!(page.redirected, route == "/moved");
                } else {
                    assert!(
                        matches!(fetched, Err(CrawlError::NotFound { .. })),
                        "{:?}",
                        fetched.err()
                    );
                }
            }
        }
    }

    /// A native fetch through `browser_fetch` fails at `overall_timeout` when the page takes
    /// longer: a page of 4 s with a deadline of 1 s.
    #[tokio::test]
    async fn a_native_fetch_fails_at_the_overall_deadline() {
        let site = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw("<html><body>slow</body></html>", "text/html")
                    .set_delay(Duration::from_secs(4)),
            )
            .mount(&site)
            .await;
        let executor = NativeBrowserExecutor::new(NativeBrowserExecutorConfig::with_workers(1))
            .expect("single-worker executor should start");
        let config = CrawlConfig {
            browser: BrowserConfig {
                backend: BrowserBackend::Native,
                mode: BrowserMode::Always,
                timeout: Duration::from_secs(10),
                overall_timeout: Duration::from_secs(1),
                ..BrowserConfig::default()
            },
            ..CrawlConfig::builder().allow_private_networks(true).build()
        };
        let started = std::time::Instant::now();
        let fetched = browser_fetch(
            &format!("{}/slow", site.uri()),
            &config,
            BrowserHandles {
                pool: None,
                native_executor: Some(&executor),
            },
            None,
            None,
            false,
            &crate::defaults::NoopRateLimiter,
        )
        .await;
        let elapsed = started.elapsed();
        assert!(
            matches!(&fetched, Err(CrawlError::BrowserTimeout { message, .. }) if message.contains("overall deadline of 1s")),
            "the fetch must fail on its deadline: {:?}",
            fetched.err()
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "the fetch must end at the deadline, not with the page: {elapsed:?}"
        );
    }

    /// A rate limiter that records the domain of each turn it is asked for.
    #[derive(Default)]
    struct RecordedTurns(std::sync::Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl crate::traits::RateLimiter for RecordedTurns {
        async fn acquire(&self, domain: &str) -> Result<(), CrawlError> {
            self.0.lock().expect("turns").push(domain.to_owned());
            Ok(())
        }

        async fn record_response(&self, _domain: &str, _status: u16) -> Result<(), CrawlError> {
            Ok(())
        }

        async fn set_crawl_delay(&self, _domain: &str, _delay: Duration) -> Result<(), CrawlError> {
            Ok(())
        }
    }

    /// A native fetch waits for the turn of its domain once, before it asks for the page.
    #[tokio::test]
    async fn a_native_fetch_takes_one_turn_of_the_rate_limiter_for_its_host() {
        let site = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/page"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("<html><body>page</body></html>", "text/html"))
            .mount(&site)
            .await;
        let executor = NativeBrowserExecutor::new(NativeBrowserExecutorConfig::with_workers(1))
            .expect("single-worker executor should start");
        let config = CrawlConfig {
            browser: BrowserConfig {
                backend: BrowserBackend::Native,
                mode: BrowserMode::Always,
                timeout: Duration::from_secs(10),
                ..BrowserConfig::default()
            },
            ..CrawlConfig::builder().allow_private_networks(true).build()
        };
        let turns = RecordedTurns::default();
        browser_fetch(
            &format!("{}/page", site.uri()),
            &config,
            BrowserHandles {
                pool: None,
                native_executor: Some(&executor),
            },
            None,
            None,
            false,
            &turns,
        )
        .await
        .expect("the page must load");
        assert_eq!(*turns.0.lock().expect("turns"), ["127.0.0.1"]);
    }

    /// A native fetch reads a page with the character set of the page, and says that its text is
    /// decoded, so nothing decodes it a second time.
    #[tokio::test]
    async fn a_native_fetch_decodes_the_page_and_says_which_character_set_it_used() {
        let body = b"<html><head><meta charset=\"iso-8859-1\"></head><body><p>caf\xe9</p></body></html>";
        let site = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/latin1"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body.to_vec(), "text/html"))
            .mount(&site)
            .await;
        let executor = NativeBrowserExecutor::new(NativeBrowserExecutorConfig::with_workers(1))
            .expect("single-worker executor should start");
        let page = native_fetch_route(&site, "/latin1", &executor, false)
            .await
            .expect("the page must load");
        assert!(
            page.response.body.contains("<p>caf\u{e9}</p>"),
            "the Latin-1 letter must be read: {}",
            page.response.body
        );
        assert_eq!(
            page.text,
            crate::tower::BodyText::Decoded {
                charset: Some("iso-8859-1".to_owned()),
            }
        );
    }
}

#[cfg(test)]
mod launch_supervision_tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::print_stderr, reason = "test-only skip announcement")]
    async fn cancelling_one_shot_after_launch_reaps_its_unclaimed_chrome() {
        let test_name = "cancelling_one_shot_after_launch_reaps_its_unclaimed_chrome";
        let Some(chrome) = crate::browser_pool::chrome_executable(None) else {
            eprintln!("skipping {test_name} because no usable Chrome was found");
            return;
        };
        let marker = format!("--crawlberg-test-launch-supervision={}", std::process::id());
        let (completed_tx, completed_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *COMPLETED_LAUNCH_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = Some(CompletedLaunchHook {
            marker: marker.clone(),
            completed: completed_tx,
            release: release_rx,
        });
        let config = CrawlConfig {
            browser: crate::types::BrowserConfig {
                chrome_path: Some(chrome),
                chrome_args: vec![marker],
                ..Default::default()
            },
            ..Default::default()
        };
        let fetch = tokio::spawn(async move {
            one_shot_fetch(
                "about:blank",
                &config,
                None,
                false,
                tokio::time::Instant::now() + config.browser.overall_timeout,
            )
            .await
        });
        let completed = tokio::time::timeout(crate::browser_pool::tests::PROCESS_TEST_WAIT, completed_rx)
            .await
            .expect("the supervised Chrome launch must finish within the process-test bound")
            .expect("the launch hook must report its result");
        let profile = match completed {
            Ok(profile) => profile,
            Err(error) => {
                let _ = release_tx.send(());
                let _ = fetch.await;
                eprintln!("skipping {test_name} because Chrome failed to launch: {error}");
                return;
            }
        };

        fetch.abort();
        match fetch.await {
            Err(error) if error.is_cancelled() => {}
            Err(_) => panic!("the public one-shot future must end by cancellation"),
            Ok(_) => panic!("the public one-shot future must not complete after abort"),
        }
        let _ = release_tx.send(());

        crate::browser_pool::tests::assert_profile_directory_is_gone_for_good(&profile);
        assert_eq!(
            crate::browser_pool::tests::chrome_process_count_for_profile(&profile),
            0,
            "no Chrome process may keep using the cancelled fetch's profile"
        );
    }

    /// A page that refuses the clear of its block patterns is not kept: it is closed and its
    /// permit is released. A page that accepts the clear, with the same settings, is kept.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::print_stderr, reason = "test-only skip announcement")]
    async fn a_page_that_refuses_the_clear_of_its_block_patterns_is_not_kept() {
        use chromiumoxide::cdp::browser_protocol::target::CloseTargetParams;
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;

        let test_name = "a_page_that_refuses_the_clear_of_its_block_patterns_is_not_kept";
        let url = "http://example.com/";
        let Some(chrome) = crate::browser_pool::chrome_executable(None) else {
            eprintln!("skipping {test_name} because no usable Chrome was found");
            return;
        };
        let wait = crate::browser_pool::tests::PROCESS_TEST_WAIT;
        // ~keep One page at most: the second page below exists only if the first one gave its permit back.
        let pool = BrowserPool::new(crate::browser_pool::BrowserPoolConfig {
            max_pages: 1,
            chrome_path: Some(chrome),
            ..Default::default()
        });
        let sessions = Arc::new(crate::browser_session_pool::BrowserSessionPool::new());
        let mut config = CrawlConfig::default();
        config.browser.session_affinity = true;
        config.browser.block_url_patterns = vec!["*.png".into()];
        config.browser_session_pool = Some(sessions.clone());

        let acquired = match pool.acquire_page_through(None, &config).await {
            Ok(acquired) => acquired,
            Err(error) => {
                pool.shutdown().await;
                eprintln!("skipping {test_name} because Chrome failed to launch: {error}");
                return;
            }
        };
        let (page, watch, permit, handler_end) = acquired.into_parts();
        let closed_target = page.target_id().clone();

        // ~keep A closed target answers no command, so the clear cannot succeed. The target is
        // ~keep closed for sure only when a command on the page fails, not when the close returns.
        page.execute(CloseTargetParams::new(closed_target.clone()))
            .await
            .expect("Chrome must close the target of the page");
        let gone_by = tokio::time::Instant::now() + wait;
        loop {
            let answer = tokio::time::timeout(Duration::from_secs(1), page.execute(EvaluateParams::new("1"))).await;
            if matches!(answer, Ok(Err(_))) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < gone_by,
                "the closed target must refuse a command within the process-test bound"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        release_pooled_page(url, &config, page, watch, permit, Some(handler_end), true).await;
        assert_eq!(
            sessions.size().await,
            0,
            "a page that can still have the patterns must not be kept"
        );

        let next = tokio::time::timeout(wait, pool.acquire_page_through(None, &config))
            .await
            .expect("the page that was not kept must give its permit back")
            .expect("the pool must open a new page");
        let (page, watch, permit, handler_end) = next.into_parts();
        assert_ne!(page.target_id(), &closed_target, "the next page must be a new one");
        page.execute(EvaluateParams::new("1"))
            .await
            .expect("the new page must answer a command");
        release_pooled_page(url, &config, page, watch, permit, Some(handler_end), true).await;
        let kept = sessions.size().await;
        sessions.shutdown().await;
        pool.shutdown().await;
        assert_eq!(kept, 1, "a page that accepts the clear is kept with the same settings");
    }
}

#[cfg(test)]
mod retry_policy_tests {
    use super::{BrowserConnectionClosed, browser_error_is_retryable};
    use crate::{CrawlConfig, CrawlError};

    #[tokio::test(start_paused = true)]
    async fn should_share_one_deadline_across_browser_retry_attempts() {
        let mut config = CrawlConfig {
            retry_count: 2,
            retry_initial_delay_ms: 0,
            retry_max_delay_ms: 0,
            ..CrawlConfig::default()
        };
        config.browser.overall_timeout = std::time::Duration::from_secs(60);
        let start = tokio::time::Instant::now();
        let result: Result<(), CrawlError> = super::retry_browser_fetch(
            "https://example.com",
            &config,
            &crate::defaults::NoopRateLimiter,
            |deadline| {
                Box::pin(async move {
                    tokio::time::timeout_at(deadline, tokio::time::sleep(std::time::Duration::from_secs(40)))
                        .await
                        .map_err(|_| CrawlError::browser_timeout("deadline"))?;
                    Err(CrawlError::browser_error_with_source(
                        "disconnect",
                        BrowserConnectionClosed { source: None },
                    ))
                })
            },
        )
        .await;
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(60));
        assert!(matches!(result, Err(CrawlError::BrowserTimeout { .. })), "{result:?}");
    }

    async fn browser_attempts_after_a_429_with_retry_after(
        retry_after: &str,
        max_delay_ms: u64,
    ) -> (usize, std::time::Duration) {
        let config = CrawlConfig {
            retry_count: 2,
            retry_initial_delay_ms: 0,
            retry_max_delay_ms: max_delay_ms,
            ..CrawlConfig::default()
        };
        let headers = std::collections::HashMap::from([("retry-after".to_string(), vec![retry_after.to_string()])]);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let start = tokio::time::Instant::now();
        let result: Result<(), CrawlError> = super::retry_browser_fetch(
            "https://example.com",
            &config,
            &crate::defaults::NoopRateLimiter,
            |_| {
                let attempt = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let headers = headers.clone();
                Box::pin(async move {
                    if attempt == 0 {
                        Err(
                            crate::http::status::status_error_with_headers(429, "https://example.com", &headers)
                                .expect("429 is an error"),
                        )
                    } else {
                        Ok(())
                    }
                })
            },
        )
        .await;
        assert_eq!(
            result.is_ok(),
            calls.load(std::sync::atomic::Ordering::SeqCst) == 2,
            "{result:?}"
        );
        (calls.load(std::sync::atomic::Ordering::SeqCst), start.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn should_wait_for_retry_after_before_retrying_a_browser_429() {
        let (calls, elapsed) = browser_attempts_after_a_429_with_retry_after("5", 60_000).await;
        assert_eq!(calls, 2);
        assert!(
            elapsed >= std::time::Duration::from_secs(5),
            "retried after {elapsed:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn should_not_retry_a_browser_429_whose_retry_after_exceeds_the_cap() {
        let (calls, _) = browser_attempts_after_a_429_with_retry_after("5", 1_000).await;
        assert_eq!(calls, 1);
    }

    struct DelayedTurn {
        permits: std::sync::Arc<tokio::sync::Semaphore>,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::traits::RateLimiter for DelayedTurn {
        async fn acquire(&self, domain: &str) -> Result<(), CrawlError> {
            assert_eq!(domain, "example.com");
            assert_eq!(
                self.permits.available_permits(),
                1,
                "domain wait must precede page acquisition"
            );
            self.calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tokio::time::sleep(std::time::Duration::from_secs(100)).await;
            Ok(())
        }
        async fn record_response(&self, _: &str, _: u16) -> Result<(), CrawlError> {
            Ok(())
        }
        async fn set_crawl_delay(&self, _: &str, _: std::time::Duration) -> Result<(), CrawlError> {
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn should_exclude_domain_waits_from_one_budget_without_holding_a_page_permit() {
        let mut config = CrawlConfig {
            retry_count: 2,
            retry_initial_delay_ms: 0,
            retry_max_delay_ms: 0,
            ..CrawlConfig::default()
        };
        config.browser.overall_timeout = std::time::Duration::from_secs(60);
        let limiter = DelayedTurn {
            permits: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            calls: Default::default(),
        };
        let start = tokio::time::Instant::now();
        let result: Result<(), CrawlError> =
            super::retry_browser_fetch("https://example.com", &config, &limiter, |deadline| {
                let permits = limiter.permits.clone();
                Box::pin(async move {
                    let _permit = permits.acquire_owned().await.unwrap();
                    tokio::time::timeout_at(deadline, tokio::time::sleep(std::time::Duration::from_secs(40)))
                        .await
                        .map_err(|_| CrawlError::browser_timeout("deadline"))?;
                    Err(CrawlError::browser_error_with_source(
                        "disconnect",
                        BrowserConnectionClosed { source: None },
                    ))
                })
            })
            .await;
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(260));
        assert_eq!(limiter.calls.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert_eq!(limiter.permits.available_permits(), 1);
        assert!(matches!(result, Err(CrawlError::BrowserTimeout { .. })), "{result:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn should_stop_retry_backoff_at_the_shared_deadline() {
        let mut config = CrawlConfig {
            retry_count: 2,
            retry_initial_delay_ms: 30_000,
            retry_max_delay_ms: 30_000,
            ..CrawlConfig::default()
        };
        config.browser.overall_timeout = std::time::Duration::from_secs(60);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let start = tokio::time::Instant::now();
        let result: Result<(), CrawlError> = super::retry_browser_fetch(
            "https://example.com",
            &config,
            &crate::defaults::NoopRateLimiter,
            |_| {
                Box::pin(async {
                    calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tokio::time::sleep(std::time::Duration::from_secs(40)).await;
                    Err(CrawlError::browser_error_with_source(
                        "disconnect",
                        BrowserConnectionClosed { source: None },
                    ))
                })
            },
        )
        .await;
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(60));
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(matches!(result, Err(CrawlError::BrowserTimeout { .. })), "{result:?}");
    }

    #[test]
    fn should_retry_disconnected_browser_but_not_other_browser_errors() {
        let config = CrawlConfig {
            retry_codes: vec![429],
            ..CrawlConfig::default()
        };
        assert!(browser_error_is_retryable(
            &CrawlError::browser_error_with_source("navigation failed", BrowserConnectionClosed { source: None }),
            &config
        ));
        assert!(!browser_error_is_retryable(
            &CrawlError::browser_error("the browser's CDP connection closed: text without a real disconnect"),
            &config
        ));
        assert!(!browser_error_is_retryable(
            &CrawlError::ssrf_violation("http://localhost", "denied"),
            &config
        ));
    }
}
