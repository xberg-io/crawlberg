//! [`CrawlEngine::scrape`]: fetch one page and run the extraction pipeline over it.

use super::{CrawlEngine, SeedUrl};
use crate::error::CrawlError;
use crate::types::*;

/// Cookie delta captured during a standalone `BrowserMode::Auto` JS render so it can be
/// merged back into `config.cookie_store` only if the rendered response is used (2xx).
#[cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "browser-chromiumoxide", feature = "browser-native")
))]
enum AutoCookieSync {
    None,
    #[cfg(feature = "browser-native")]
    Native {
        before: Vec<crawlberg_browser::adapter::NativeStoredCookie>,
        after: Vec<crawlberg_browser::adapter::NativeStoredCookie>,
    },
    #[cfg(feature = "browser-chromiumoxide")]
    Chromiumoxide {
        seed: Vec<BrowserCookie>,
        before: Vec<BrowserCookie>,
        after: Vec<BrowserCookie>,
    },
}

/// Whether `browser_profile` reaches the Chrome a render uses. An external `browser.endpoint` and
/// a shared browser pool both ignore it.
#[cfg(all(not(target_arch = "wasm32"), feature = "browser-chromiumoxide"))]
fn browser_profile_in_effect(config: &CrawlConfig, has_pool: bool) -> bool {
    config.browser_profile.is_some() && config.browser.endpoint.is_none() && !has_pool
}

impl CrawlEngine {
    /// Scrape a single URL, returning the extracted data.
    ///
    /// On native targets, routes the request through the Tower service stack
    /// (rate limiting, UA rotation) then runs the extraction pipeline.
    /// On wasm, performs a direct HTTP fetch without the Tower stack.
    ///
    /// Browser fallback behaviour (native + `browser` feature only):
    /// - `BrowserMode::Always`: skips HTTP entirely, goes straight to headless Chrome.
    /// - `BrowserMode::Auto` + WAF blocked: falls back to headless Chrome when the
    ///   Tower stack returns `CrawlError::WafBlocked`.
    /// - `BrowserMode::Auto` + JS detected: after extraction, if `js_render_hint` is
    ///   `true` and the browser has not been used yet, re-fetches with headless Chrome
    ///   and re-runs the extraction pipeline on the rendered HTML.
    pub async fn scrape(&self, url: &str) -> Result<ScrapeResult, CrawlError> {
        let (engine, seed) = self.admit(url)?;
        engine.scrape_seed(&seed).await
    }

    /// Scrape an admitted seed URL. See [`CrawlEngine::scrape`].
    pub(crate) async fn scrape_seed(&self, seed: &SeedUrl) -> Result<ScrapeResult, CrawlError> {
        self.scrape_in_scope(seed.as_str(), None).await
    }

    /// Scrape `url` under the credential scope this engine's seed admission set.
    ///
    /// The sequential crawl loop scrapes each frontier entry through this, not through
    /// [`CrawlEngine::scrape`], which would admit the entry as a new seed and scope the
    /// credentials to the entry's host.
    ///
    /// `forced_user_agent` pins the agent this fetch sends, ahead of the configured default.
    /// `scrape_seed()` above passes `None`; the sequential crawl loop passes its per-page
    /// rotation pick, so the agent that judged this page's robots.txt is the agent the fetch
    /// sends (crawlberg#483).
    #[tracing::instrument(name = "crawl.engine.scrape", skip_all, fields(url.full = %crate::net::redact::redact_url_for_span(url)))]
    pub(super) async fn scrape_in_scope(
        &self,
        url: &str,
        forced_user_agent: Option<&str>,
    ) -> Result<ScrapeResult, CrawlError> {
        self.scrape_preflight()?;

        // ~keep Short-circuit chromiumoxide BrowserMode::Always/Stealth when a screenshot was
        // ~keep requested: the generic `fetch_response`/`follow_redirects` path converts to
        // ~keep `CrawlResponse`, which drops the screenshot bytes captured on `HttpResponse`
        // ~keep (see `browser_http_to_crawl`).
        #[cfg(all(not(target_arch = "wasm32"), feature = "browser-chromiumoxide"))]
        if self.config.capture_screenshot
            && self.config.browser.backend == crate::types::BrowserBackend::Chromiumoxide
            && matches!(
                self.config.browser.mode,
                crate::types::BrowserMode::Always | crate::types::BrowserMode::Stealth
            )
        {
            return self.chromiumoxide_screenshot_scrape(url).await;
        }

        #[cfg(not(target_arch = "wasm32"))]
        let (final_url, response, page_scan, browser_used_for_fetch, redirect_count) = {
            use super::redirect::{Hop, RedirectResolution, follow_redirects};

            let max_redirects = self.config.max_redirects;
            // ~keep A native render in BrowserMode::Always/Stealth takes the same redirect chain as every
            // ~keep other scrape, so a meta refresh and a not-found seed end as in HTTP mode, and
            // ~keep it works on a build without the `browser` feature, which `fetch_response` needs.
            #[cfg(feature = "browser-native")]
            let hop = if matches!(
                self.config.browser.mode,
                crate::types::BrowserMode::Always | crate::types::BrowserMode::Stealth
            ) && self.config.browser.backend == crate::types::BrowserBackend::Native
            {
                Hop::NativeRender
            } else {
                Hop::Fetch
            };
            #[cfg(not(feature = "browser-native"))]
            let hop = Hop::Fetch;
            let outcome = match follow_redirects(self, url, max_redirects, None, forced_user_agent, hop).await? {
                RedirectResolution::Fetched(outcome) => outcome,
                // ~keep Only a crawl policy refuses a hop, and a scrape passes none: it reports
                // ~keep robots.txt through `ScrapeResult::is_allowed` and fetches either way.
                // ~keep Reporting the refusal keeps this arm correct for a caller that does pass
                // ~keep one, where a panic or a discarded refusal would not be.
                RedirectResolution::Refused { refusal, .. } => return Err(refusal.into_error()),
            };

            if outcome.final_response.soft_error
                || (outcome.final_response.status == 404
                    && outcome.final_response.body.is_empty()
                    && outcome.redirect_count > 0)
            {
                return Ok(self.bodyless_status_result(outcome.final_response.status, outcome.final_url));
            }
            (
                outcome.final_url,
                outcome.final_response,
                outcome.page_scan,
                outcome.browser_used,
                outcome.redirect_count,
            )
        };

        #[cfg(target_arch = "wasm32")]
        let (final_url, response, browser_used_for_fetch) = self.wasm_fetch_for_scrape(url, forced_user_agent).await?;
        #[cfg(target_arch = "wasm32")]
        let page_scan = None;
        #[cfg(target_arch = "wasm32")]
        let redirect_count = 0;

        self.scrape_resolved(final_url, response, page_scan, browser_used_for_fetch, redirect_count)
            .await
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) async fn scrape_redirect_outcome(
        &self,
        outcome: super::redirect::RedirectOutcome,
    ) -> Result<ScrapeResult, CrawlError> {
        if outcome.final_response.soft_error
            || (outcome.final_response.status == 404
                && outcome.final_response.body.is_empty()
                && outcome.redirect_count > 0)
        {
            return Ok(self.bodyless_status_result(outcome.final_response.status, outcome.final_url));
        }
        self.scrape_resolved(
            outcome.final_url,
            outcome.final_response,
            outcome.page_scan,
            outcome.browser_used,
            outcome.redirect_count,
        )
        .await
    }

    pub(super) async fn scrape_resolved(
        &self,
        final_url: String,
        response: crate::tower::CrawlResponse,
        page_scan: Option<crate::html::PageScan>,
        browser_used_for_fetch: bool,
        redirect_count: usize,
    ) -> Result<ScrapeResult, CrawlError> {
        #[cfg(not(all(
            not(target_arch = "wasm32"),
            any(feature = "browser-chromiumoxide", feature = "browser-native")
        )))]
        let _ = redirect_count;

        let mut result = crate::scrape::scrape_from_crawl_response(
            &final_url,
            &response,
            page_scan,
            self,
            self.document_filter.as_deref(),
        )
        .await?;
        result.browser_used = browser_used_for_fetch;
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(extras) = response.landed.and_then(|landed| landed.extras) {
            result.browser = Some(extras);
        }

        #[cfg(all(
            not(target_arch = "wasm32"),
            any(feature = "browser-chromiumoxide", feature = "browser-native")
        ))]
        if self.should_auto_js_render(&result, browser_used_for_fetch) {
            return self.try_auto_js_render(&final_url, result, redirect_count).await;
        }

        // ~keep Without the browser feature, BrowserMode::Always still reports browser_used for binding parity.
        #[cfg(not(feature = "browser-chromiumoxide"))]
        if self.config.browser.mode == crate::types::BrowserMode::Always {
            result.browser_used = true;
        }

        Ok(result)
    }

    #[cfg(all(
        not(target_arch = "wasm32"),
        any(test, feature = "browser-chromiumoxide", feature = "browser-native")
    ))]
    pub(super) const fn strategy_reaches_browser(strategy: EscalationStrategy) -> bool {
        match strategy {
            EscalationStrategy::BrowserOnly | EscalationStrategy::BypassThenBrowser => true,
            EscalationStrategy::None | EscalationStrategy::BypassOnly | EscalationStrategy::BypassFirst => false,
        }
    }

    #[cfg(all(
        not(target_arch = "wasm32"),
        any(feature = "browser-chromiumoxide", feature = "browser-native")
    ))]
    fn auto_browser_backend_available(&self) -> bool {
        match self.config.browser.backend {
            BrowserBackend::Chromiumoxide => cfg!(feature = "browser-chromiumoxide"),
            BrowserBackend::Native => cfg!(feature = "browser-native"),
        }
    }

    #[cfg(all(
        not(target_arch = "wasm32"),
        any(feature = "browser-chromiumoxide", feature = "browser-native")
    ))]
    fn should_auto_js_render(&self, result: &ScrapeResult, browser_used_for_fetch: bool) -> bool {
        if browser_used_for_fetch
            || self.config.browser.mode != BrowserMode::Auto
            || !result.js_render_hint
            || result.was_skipped
            || !(200..300).contains(&result.status_code)
            || !crate::html::is_browser_renderable_content_type(&result.content_type)
            || !self.auto_browser_backend_available()
        {
            return false;
        }
        let strategy = self.config.dispatch.as_ref().map(|d| d.strategy).unwrap_or_default();
        Self::strategy_reaches_browser(strategy)
    }

    #[cfg(all(
        not(target_arch = "wasm32"),
        any(feature = "browser-chromiumoxide", feature = "browser-native")
    ))]
    async fn try_auto_js_render(
        &self,
        final_url: &str,
        result: ScrapeResult,
        redirect_count: usize,
    ) -> Result<ScrapeResult, CrawlError> {
        if let Some(budget) = self.config.dispatch.as_ref().and_then(|d| d.escalation_budget.as_ref())
            && budget.try_consume(Self::tier_cost_cents(Tier::Browser)).await.is_err()
        {
            tracing::debug!(
                url = %crate::net::redact::redact_url_for_log(final_url),
                "skipping BrowserMode::Auto JS render fallback: escalation budget exhausted"
            );
            return Ok(result);
        }

        Self::record_escalation(Tier::Http, Tier::Browser, &EscalationReason::RenderNeeded);

        let remaining_redirects = self.config.max_redirects.saturating_sub(redirect_count);
        match self.auto_js_browser_render(final_url, remaining_redirects).await {
            // ~keep With `soft_http_errors` an error status is a result, not an error. The HTTP fetch
            // ~keep of this page succeeded, so a browser that is refused must not replace it.
            Ok((_, rendered_resp, _, _)) if !(200..300).contains(&rendered_resp.status) => {
                tracing::warn!(
                    url = %crate::net::redact::redact_url_for_log(final_url),
                    status = rendered_resp.status,
                    "BrowserMode::Auto JS render got an error status; returning HTTP result"
                );
                Ok(result)
            }
            Ok((rendered_url, rendered_resp, extras, cookie_sync)) => {
                let mut rendered = crate::scrape::scrape_from_crawl_response(
                    &rendered_url,
                    &rendered_resp,
                    None,
                    self,
                    self.document_filter.as_deref(),
                )
                .await?;
                if let Some(store) = self.config.cookie_store.as_deref() {
                    match cookie_sync {
                        AutoCookieSync::None => {}
                        #[cfg(feature = "browser-native")]
                        AutoCookieSync::Native { before, after } => {
                            crate::native_browser::sync_native_cookie_delta(
                                store,
                                &before,
                                &after,
                                final_url,
                                &rendered_url,
                            );
                        }
                        #[cfg(feature = "browser-chromiumoxide")]
                        AutoCookieSync::Chromiumoxide { seed, before, after } => {
                            crate::browser::sync_http_store_delta(
                                store,
                                &seed,
                                &before,
                                &after,
                                final_url,
                                &rendered_url,
                            );
                        }
                    }
                }
                rendered.browser_used = true;
                if let Some(extras) = extras.or_else(|| rendered_resp.landed.and_then(|landed| landed.extras)) {
                    rendered.browser = Some(extras);
                }
                if !result.ssrf_refused_urls.is_empty() {
                    let mut refused = result.ssrf_refused_urls;
                    refused.append(&mut rendered.ssrf_refused_urls);
                    rendered.ssrf_refused_urls = refused;
                }
                Ok(rendered)
            }
            // ~keep Never swallow an SSRF violation from the browser re-fetch (e.g. DNS rebinding
            // ~keep or a client-side redirect to a private address).
            Err(error @ CrawlError::SsrfPolicyViolation { .. }) => Err(error),
            Err(error) => {
                // ~keep The message can name the URL with its query values, so only its stable
                // ~keep class prefix and the response status are logged.
                let message = error.to_string();
                tracing::warn!(
                    url = %crate::net::redact::redact_url_for_log(final_url),
                    error_class = message.split_once(':').map_or("unknown", |(class, _)| class),
                    status = ?crate::http::error_status(&error),
                    "BrowserMode::Auto JS render fallback failed; returning HTTP result"
                );
                Ok(result)
            }
        }
    }

    #[cfg(all(
        not(target_arch = "wasm32"),
        any(feature = "browser-chromiumoxide", feature = "browser-native")
    ))]
    async fn auto_js_browser_render(
        &self,
        url: &str,
        max_redirects: usize,
    ) -> Result<
        (
            String,
            crate::tower::CrawlResponse,
            Option<BrowserExtras>,
            AutoCookieSync,
        ),
        CrawlError,
    > {
        let mut render_engine = self.clone();
        render_engine.config.max_redirects = max_redirects;

        #[cfg(feature = "browser-native")]
        if self.config.browser.backend == BrowserBackend::Native {
            let seeded_from_store =
                self.native_cookies.is_none() && self.config.cookies_enabled && self.config.cookie_store.is_some();
            let mut native_state = if seeded_from_store {
                let prior_cookies: Vec<_> = self
                    .config
                    .cookie_store
                    .as_deref()
                    .map(|store| {
                        store
                            .unexpired_cookies()
                            .into_iter()
                            .map(crate::native_browser::stored_cookie_to_native)
                            .collect()
                    })
                    .unwrap_or_default();
                crawlberg_browser::adapter::NativeRenderState::from_stored_cookies(&prior_cookies)
            } else {
                crawlberg_browser::adapter::NativeRenderState::new(&[])
            };
            let before_cookies = if seeded_from_store {
                native_state.snapshot_stored_cookies()
            } else {
                Vec::new()
            };
            let (mut crawl_resp, _) = render_engine.native_render(url, &mut native_state).await?;
            let current_url = crawl_resp
                .landed
                .as_ref()
                .map(|landed| landed.url.as_str())
                .filter(|landed| !landed.is_empty())
                .unwrap_or(url);
            if let Some(error) = super::redirect::stopped_navigation_error(&crawl_resp, url, current_url) {
                return Err(error);
            }
            let landed_url = self.validated_rendered_url(url, &crawl_resp).await?;
            let extras = crawl_resp.landed.as_mut().and_then(|landed| landed.extras.take());
            let cookie_sync = if seeded_from_store {
                AutoCookieSync::Native {
                    before: before_cookies,
                    after: native_state.snapshot_stored_cookies(),
                }
            } else {
                AutoCookieSync::None
            };
            return Ok((landed_url, crawl_resp, extras, cookie_sync));
        }
        #[cfg(feature = "browser-chromiumoxide")]
        {
            // ~keep A browser profile holds its own logins; seeding would overwrite them.
            let seeded_from_store = self.crawl_cookies.is_none()
                && !browser_profile_in_effect(&self.config, self.browser_pool().is_some())
                && self.config.cookies_enabled
                && self.config.cookie_store.is_some();
            let prior_cookies = if seeded_from_store {
                self.config
                    .cookie_store
                    .as_deref()
                    .map(|store| crate::browser::cookies_from_http_store_for_url(store, url))
                    .filter(|cookies| !cookies.is_empty())
            } else {
                None
            };
            let mut page = render_engine
                .browser_fetch(url, prior_cookies.as_deref(), false)
                .await?;
            if let Some(error) =
                super::redirect::stopped_navigation_error(&page.response, url, &page.response.final_url)
            {
                return Err(error);
            }
            let cookie_sync = if seeded_from_store {
                AutoCookieSync::Chromiumoxide {
                    seed: prior_cookies.unwrap_or_default(),
                    before: std::mem::take(&mut page.baseline_cookies),
                    after: page.cookies.clone(),
                }
            } else {
                AutoCookieSync::None
            };
            let (mut crawl_resp, mut extras) = Self::browser_http_to_crawl(page);
            if extras.is_none() {
                extras = crawl_resp.landed.as_mut().and_then(|landed| landed.extras.take());
            }
            let landed_url = self.validated_rendered_url(url, &crawl_resp).await?;
            Ok((landed_url, crawl_resp, extras, cookie_sync))
        }
        #[cfg(not(feature = "browser-chromiumoxide"))]
        Err(CrawlError::unsupported("Browser tier requires the 'browser' feature"))
    }

    #[cfg(all(
        not(target_arch = "wasm32"),
        any(feature = "browser-chromiumoxide", feature = "browser-native")
    ))]
    async fn validated_rendered_url(
        &self,
        requested_url: &str,
        response: &crate::tower::CrawlResponse,
    ) -> Result<String, CrawlError> {
        let Some(landed) = response.landed.as_ref() else {
            return Ok(requested_url.to_owned());
        };
        if landed.url.is_empty() || landed.url == requested_url {
            return Ok(requested_url.to_owned());
        }
        let Some(parsed) = url::Url::parse(&landed.url)
            .ok()
            .filter(crate::html::is_fetchable_scheme)
        else {
            return Ok(requested_url.to_owned());
        };
        if let Err(error) = crate::net::ssrf::validate_url(&parsed, &self.config.ssrf).await {
            return Err(CrawlError::ssrf_violation(parsed, error.to_string()));
        }
        Ok(landed.url.clone())
    }

    pub(super) fn scrape_preflight(&self) -> Result<(), CrawlError> {
        self.config.validate()?;
        #[cfg(not(target_arch = "wasm32"))]
        self.warn_if_capture_screenshot_is_a_no_op();
        Ok(())
    }

    /// Warn when `capture_screenshot` is set on a configuration that cannot honour it.
    ///
    /// ~keep `capture_screenshot` is only ever honored by the chromiumoxide short-circuit in
    /// ~keep `scrape` (BrowserMode::Always/Stealth): every other path returns a
    /// ~keep `crate::tower::CrawlResponse`, which has no field to carry screenshot bytes
    /// ~keep through `redirect::follow_redirects`/`run_tier`. Warn proactively here instead of
    /// ~keep leaving the caller to discover the silent no-op from an empty
    /// ~keep `ScrapeResult::screenshot`.
    #[cfg(not(target_arch = "wasm32"))]
    fn warn_if_capture_screenshot_is_a_no_op(&self) {
        if !self.config.capture_screenshot {
            return;
        }
        let will_capture = cfg!(feature = "browser-chromiumoxide")
            && self.config.browser.backend == crate::types::BrowserBackend::Chromiumoxide
            && matches!(
                self.config.browser.mode,
                crate::types::BrowserMode::Always | crate::types::BrowserMode::Stealth
            );
        if !will_capture {
            tracing::warn!(
                backend = ?self.config.browser.backend,
                mode = ?self.config.browser.mode,
                "capture_screenshot has no effect for this configuration: scrape() only captures \
                 a screenshot with BrowserBackend::Chromiumoxide and BrowserMode::Always or Stealth"
            );
        }
    }

    /// Render `url` with the native backend, as one hop of a scrape's redirect chain. The render
    /// starts from `state` and leaves its cookies and site-for-cookies there for the next hop.
    #[cfg(all(not(target_arch = "wasm32"), feature = "browser-native"))]
    pub(super) async fn native_render(
        &self,
        url: &str,
        state: &mut crawlberg_browser::adapter::NativeRenderState,
    ) -> Result<(crate::tower::CrawlResponse, bool), CrawlError> {
        let domain = url::Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned));
        for attempt in 0..=self.config.retry_count {
            if let Some(domain) = domain.as_deref() {
                self.browser_rate_limiter.acquire(domain).await?;
            }
            match self.native_render_once(url, state).await {
                Err(error)
                    if attempt < self.config.retry_count
                        && crate::http::should_retry_error(&error, &self.config.retry_codes) =>
                {
                    let Some(delay) = crate::http::retry_delay_ms(
                        &error,
                        u32::try_from(attempt).unwrap_or(u32::MAX),
                        self.config.retry_initial_delay_ms,
                        self.config.retry_max_delay_ms,
                    ) else {
                        return Err(error);
                    };
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                }
                outcome => return outcome,
            }
        }
        Err(CrawlError::other("native browser retry exhausted"))
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "browser-native"))]
    async fn native_render_once(
        &self,
        url: &str,
        state: &mut crawlberg_browser::adapter::NativeRenderState,
    ) -> Result<(crate::tower::CrawlResponse, bool), CrawlError> {
        let native_executor = self.native_browser_executor.as_deref().ok_or_else(|| {
            CrawlError::browser_error("native browser executor is not available for BrowserBackend::Native")
        })?;
        if let Some(cookies) = &self.native_cookies {
            state.share_cookies_from(cookies);
        }
        let (response, refused, redirects, charset, result_cookies) =
            crate::native_browser::native_browser_render(url, &self.config, state, native_executor).await?;
        let response = crate::http::rendered_status_outcome(response, redirects > 0, &self.config)?;
        // ~keep The native backend decoded the document, with the character set it reports. It
        // ~keep never reads `config.user_agents`, so `sent_user_agent` stays unset.
        let body = crate::tower::ResponseBody::Text {
            text: response.body,
            charset,
        };
        let crawl_resp =
            crate::tower::CrawlResponse::new(response.status, response.content_type, response.headers, body)
                .with_landed(Some(Box::new(crate::tower::Landing {
                    url: response.final_url,
                    redirects,
                    refused,
                    extras: response.browser_extras,
                    result_cookies,
                    cookies: Vec::new(),
                    partial: None,
                })));
        Ok((crawl_resp, true))
    }

    /// Scrape through chromiumoxide, keeping the screenshot it captured.
    #[cfg(all(not(target_arch = "wasm32"), feature = "browser-chromiumoxide"))]
    async fn chromiumoxide_screenshot_scrape(&self, url: &str) -> Result<ScrapeResult, CrawlError> {
        let mut page = self.browser_fetch(url, None, true).await?;

        // ~keep This fetch does not go through `follow_redirects`, so it applies the rule of the
        // ~keep chain for a redirect that Chrome stopped on.
        if let Some(error) = super::redirect::stopped_navigation_error(&page.response, url, &page.response.final_url) {
            return Err(error);
        }

        let screenshot = page.response.screenshot.take();
        let final_url = page.response.final_url.clone();
        let (crawl_resp, _extras) = Self::browser_http_to_crawl(page);
        let mut result = crate::scrape::scrape_from_crawl_response(
            &final_url,
            &crawl_resp,
            None,
            self,
            self.document_filter.as_deref(),
        )
        .await?;
        result.browser_used = true;
        if let Some(bytes) = screenshot {
            result.screenshot_base64 = Some(crate::interact::encode_screenshot_base64(&bytes));
            result.screenshot = Some(bytes);
        }
        Ok(result)
    }

    /// The result reported for a status whose body is empty.
    ///
    /// ~keep Synthesized empty 4xx responses return minimal results instead of parsing an
    /// ~keep empty body as HTML.
    #[cfg(not(target_arch = "wasm32"))]
    fn bodyless_status_result(&self, status_code: u16, final_url: String) -> ScrapeResult {
        ScrapeResult {
            status_code,
            final_url,
            content_type: String::new(),
            html: String::new(),
            body_size: 0,
            metadata: PageMetadata::default(),
            links: Vec::new(),
            images: Vec::new(),
            feeds: Vec::new(),
            json_ld: Vec::new(),
            is_allowed: true,
            crawl_delay: None,
            noindex_detected: false,
            nofollow_detected: false,
            x_robots_tag: None,
            is_pdf: false,
            was_skipped: false,
            detected_charset: None,
            auth_header_sent: self.config.auth.is_some(),
            response_meta: None,
            assets: Vec::new(),
            js_render_hint: false,
            browser_used: false,
            markdown: None,
            extracted_data: None,
            extraction_meta: None,
            screenshot: None,
            screenshot_base64: None,
            downloaded_document: None,
            browser: None,
            ssrf_refused_urls: Vec::new(),
        }
    }

    /// Fetch `url` on wasm32, where the browser's own `fetch` already followed redirects.
    ///
    /// `forced_user_agent`, when given, is the wasm crawl loop's own per-page rotation pick
    /// (crawlberg#483): it goes out as the one `user-agent` header this fetch sends, replacing
    /// (not adding to) the configured default -- see `http::send_hop_request`. `None` sends the
    /// configured default, unchanged, exactly as a standalone `scrape()` always has.
    ///
    /// ~keep Also compiled under `cfg(test)` so a native test can pin the header this builds:
    /// ~keep wasm32 has no test runner in this repo.
    #[cfg(any(target_arch = "wasm32", test))]
    pub(super) async fn wasm_fetch_for_scrape(
        &self,
        url: &str,
        forced_user_agent: Option<&str>,
    ) -> Result<(String, crate::tower::CrawlResponse, bool), CrawlError> {
        let client = crate::http::build_client(&self.config)?;
        let extra_headers = match forced_user_agent {
            Some(agent) => std::collections::HashMap::from([("user-agent".to_owned(), agent.to_owned())]),
            None => std::collections::HashMap::new(),
        };
        let fetched = crate::http::fetch_with_retry(
            url,
            &self.config,
            &extra_headers,
            &client,
            crate::http::RefreshRedirects::Ignore,
            crate::http::Fetched::Page,
            &mut crate::http::AdmitEvery,
        )
        .await;
        let resp = match fetched {
            Ok(page) => page.response,
            Err(error) => self.wasm_soft_error_response(&error).ok_or(error)?,
        };
        // ~keep On wasm, browser fetch follows redirects; `resp.final_url` is the post-redirect URL.
        let post_redirect_url = resp.final_url.clone();
        let crawl_resp = crate::tower::CrawlResponse::new(
            resp.status,
            resp.content_type,
            resp.headers,
            crate::tower::ResponseBody::Bytes(resp.body_bytes),
        )
        .with_sent_user_agent(forced_user_agent.map(str::to_owned));
        Ok((post_redirect_url, crawl_resp, false))
    }
    #[cfg(any(target_arch = "wasm32", test))]
    fn wasm_soft_error_response(&self, error: &CrawlError) -> Option<crate::http::HttpResponse> {
        if !self.config.soft_http_errors {
            return None;
        }
        let refused = crate::http::refused_response(error)?;
        Some(crate::http::HttpResponse {
            status: refused.status.0,
            content_type: refused.content_type.clone(),
            body: String::from_utf8_lossy(&refused.body).into_owned(),
            body_bytes: refused.body.clone(),
            headers: refused.headers.clone(),
            browser_extras: None,
            final_url: refused.final_url.clone(),
            screenshot: None,
        })
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[cfg(feature = "browser-chromiumoxide")]
    #[test]
    fn a_browser_profile_is_in_effect_only_for_a_chrome_launched_with_it() {
        let mut config = CrawlConfig::default();
        assert!(!browser_profile_in_effect(&config, false), "no profile");
        config.browser_profile = Some("work".to_owned());
        assert!(browser_profile_in_effect(&config, false));
        assert!(!browser_profile_in_effect(&config, true), "a shared pool ignores it");
        config.browser.endpoint = Some("ws://127.0.0.1:9222/devtools/browser/x".to_owned());
        assert!(!browser_profile_in_effect(&config, false), "an endpoint ignores it");
    }

    #[test]
    fn strategy_reaches_browser_matches_escalation_chain() {
        assert!(CrawlEngine::strategy_reaches_browser(EscalationStrategy::BrowserOnly));
        assert!(CrawlEngine::strategy_reaches_browser(
            EscalationStrategy::BypassThenBrowser
        ));
        assert!(!CrawlEngine::strategy_reaches_browser(EscalationStrategy::None));
        assert!(!CrawlEngine::strategy_reaches_browser(EscalationStrategy::BypassOnly));
        assert!(!CrawlEngine::strategy_reaches_browser(EscalationStrategy::BypassFirst));
    }
}
