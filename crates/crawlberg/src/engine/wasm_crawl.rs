//! The wasm32 crawl loop.
//!
//! ~keep The loop body also compiles under `cfg(test)` on native targets, so the tests at
//! ~keep the bottom of this file can exercise it: `wasm32-unknown-unknown` has no test
//! ~keep runner wired up in this repo, and without this the only check on this code is that
//! ~keep it compiles. Only the wasm32 entry points below are wasm-only.

#![cfg(any(target_arch = "wasm32", test))]

use super::chain_claim::ChainClaim;
use super::link_scope::{LinkScopePolicy, link_in_scope};
use super::{CrawlEngine, DEFAULT_MAX_LINKS_PER_PAGE, take_selected};
use crate::error::CrawlError;
use crate::telemetry::attributes::URL_FULL;
use crate::traits::*;
use crate::types::*;

/// Wasm-specific sequential multi-page crawl implementations.
///
/// The native crawl loop uses `tokio::spawn`, `JoinSet`, and `Semaphore` which do not
/// compile to `wasm32-unknown-unknown`. These implementations drive the same BFS/DFS/
/// strategy logic sequentially using `.await` only — no concurrency primitives.
impl CrawlEngine {
    /// Convert a `ScrapeResult` into a `CrawlPageResult` at the given depth.
    fn scrape_to_crawl_page(
        scrape: ScrapeResult,
        url: &str,
        original_url: &str,
        depth: usize,
        base_host: &str,
    ) -> CrawlPageResult {
        let domain = url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_owned()))
            .unwrap_or_default();
        let stayed_on_domain = domain == base_host;
        CrawlPageResult {
            url: url.to_owned(),
            original_url: original_url.to_owned(),
            normalized_url: crate::normalize::normalize_url(url),
            status_code: scrape.status_code,
            content_type: scrape.content_type,
            html: scrape.html,
            body_size: scrape.body_size,
            metadata: scrape.metadata,
            links: scrape.links,
            images: scrape.images,
            feeds: scrape.feeds,
            json_ld: scrape.json_ld,
            depth,
            stayed_on_domain,
            was_skipped: scrape.was_skipped,
            is_pdf: scrape.is_pdf,
            detected_charset: scrape.detected_charset,
            markdown: scrape.markdown,
            extracted_data: scrape.extracted_data,
            extraction_meta: scrape.extraction_meta,
            downloaded_document: scrape.downloaded_document,
            browser_used: scrape.browser_used,
            // ~keep The browser's own `fetch` already followed redirects (see `scrape`'s
            // ~keep wasm32 path), so `scrape.final_url` is this page's post-redirect URL and
            // ~keep there is no per-hop count to report AT THE PAGE LEVEL. Two limits this
            // ~keep does not excuse: `note_page_outcome` increments the crawl-wide
            // ~keep `redirect_count` only for the depth-0 seed, from `final_url != entry.url`,
            // ~keep so it is a did-the-seed-redirect flag rather than a hop count; and
            // ~keep `wasm_fetch_for_scrape` -- the fetch this reasoning is about -- is
            // ~keep `#[cfg(target_arch = "wasm32")]`, so this file's tests under plain
            // ~keep `cargo test` drive the loop against the NATIVE fetch path. Real wasm
            // ~keep redirect behaviour has no executing test.
            final_url: scrape.final_url,
            redirect_count: 0,
            noindex_detected: scrape.noindex_detected,
            nofollow_detected: scrape.nofollow_detected,
            ssrf_refused_urls: scrape.ssrf_refused_urls,
        }
    }

    /// Crawl a website starting from `url`.
    ///
    /// Implements a sequential BFS/strategy-driven crawl loop. Follows links discovered
    /// during scraping and applies `max_depth`, `max_pages`, host scope,
    /// `allow_subdomains`, `include_paths`, `exclude_paths`, and the configured
    /// `CrawlStrategy`. No concurrency primitives are used — each page is awaited
    /// sequentially, which is correct for the wasm single-threaded executor.
    pub(super) async fn crawl_sequential(&self, seed: &super::SeedUrl) -> Result<CrawlResult, CrawlError> {
        // ~keep Stripped once, here, before the seed is planned, robots-checked, or
        // ~keep dedup-keyed, mirroring the native crawl loop -- every later use of the seed
        // ~keep (fetch, `final_url`, `normalized_url`) derives from this string, so one strip
        // ~keep keeps them all consistent.
        let stripped_seed = crate::helpers::strip_seed_tracking_params(&self.config, seed.as_str());
        let url = stripped_seed.as_str();
        tracing::Span::current().record(
            URL_FULL,
            tracing::field::display(crate::net::redact::redact_url_for_span(url)),
        );
        self.config.validate()?;

        let plan = SequentialPlan::new(url, &self.config)?;
        self.seed_sequential_frontier(url, seed.as_str()).await?;

        let mut state = SequentialState::new(url);
        if let Some(blocked) = self.drive_sequential_loop(&plan, &mut state).await? {
            return Ok(blocked);
        }
        self.finish_sequential_crawl(state, plan.max_pages).await
    }

    /// Resolve the robots.txt outcome `agent` sees at `url`'s origin, reusing `cache` so a
    /// repeated agent (the rotation list is usually short) does not refetch it.
    ///
    /// ~keep robots.txt is judged for the SAME agent the page fetch itself sends, picked once
    /// per page by the caller -- mirroring native's `redirect.rs::admits`, which reads
    /// `choose_request_user_agent` for exactly this reason (crawlberg#483). `respect_robots_txt
    /// = false` never fetches at all, matching the loop's previous behaviour.
    async fn wasm_robots_outcome_for(
        &self,
        url: &str,
        agent: &str,
        cache: &mut std::collections::HashMap<String, std::sync::Arc<crate::helpers::RobotsOutcome>>,
    ) -> Result<std::sync::Arc<crate::helpers::RobotsOutcome>, CrawlError> {
        if !self.config.respect_robots_txt {
            return Ok(std::sync::Arc::new(crate::helpers::RobotsOutcome::AllowAll));
        }
        let Ok(parsed) = url::Url::parse(url) else {
            return Ok(std::sync::Arc::new(crate::helpers::RobotsOutcome::AllowAll));
        };
        let key = format!(
            "{}://{}:{}|{}",
            parsed.scheme(),
            parsed.host_str().unwrap_or_default(),
            parsed.port_or_known_default().unwrap_or(0),
            agent
        );
        if let Some(outcome) = cache.get(&key) {
            return Ok(outcome.clone());
        }
        let client = crate::http::build_client(&self.config)?;
        let outcome =
            std::sync::Arc::new(crate::helpers::fetch_robots_outcome(url, &self.config, &client, agent).await);
        cache.insert(key, outcome.clone());
        Ok(outcome)
    }

    /// The result for a site whose robots.txt forbids the crawl outright.
    async fn robots_blocked_result(&self, url: &str, reason: &str) -> CrawlResult {
        let error = format!("robots_unreachable: {reason}");
        self.event_emitter
            .on_error(&crate::traits::ErrorEvent {
                url: url.to_owned(),
                error: error.clone(),
            })
            .await;
        let _ = self
            .store
            .on_complete(&CrawlStats {
                pages_crawled: 0,
                pages_failed: 0,
                urls_discovered: 0,
                urls_filtered: 0,
                elapsed: std::time::Duration::ZERO,
            })
            .await;
        self.event_emitter
            .on_complete(&crate::traits::CompleteEvent { pages_crawled: 0 })
            .await;
        // ~keep `was_skipped` + `error` rather than a new field: `CrawlResult` is generated
        // into every language binding and is not `#[non_exhaustive]`.
        CrawlResult::new(CrawlOutcome {
            pages: Vec::new(),
            final_url: url.to_owned(),
            redirect_count: 0,
            was_skipped: true,
            error: Some(error),
            cookies: Vec::new(),
            stayed_on_domain: true,
        })
    }

    /// Put the seed on the frontier as the depth-0 entry, marking it seen first.
    async fn seed_sequential_frontier(&self, url: &str, original_url: &str) -> Result<(), CrawlError> {
        let seed_dedup = crate::normalize::normalize_url_for_dedup(url, self.config.dedup_include_query);
        self.frontier.mark_seen(&seed_dedup).await?;
        self.frontier
            .push(FrontierEntry {
                url: url.to_owned(),
                original_url: Some(original_url.to_owned()),
                depth: 0,
                doc_depth: 0,
                priority: 1.0,
            })
            .await
    }

    /// Fetch one page at a time until a limit, the strategy, or an empty frontier stops it.
    ///
    /// Returns `Ok(Some(result))` when the seed's own robots.txt is unreachable -- the crawl
    /// never really starts, and the caller reports that result directly instead of running
    /// `finish_sequential_crawl` -- and `Ok(None)` once the loop ends normally.
    async fn drive_sequential_loop(
        &self,
        plan: &SequentialPlan,
        state: &mut SequentialState,
    ) -> Result<Option<CrawlResult>, CrawlError> {
        let mut robots_cache: std::collections::HashMap<String, std::sync::Arc<crate::helpers::RobotsOutcome>> =
            std::collections::HashMap::new();
        loop {
            if state.window.is_empty() {
                state.window = self.frontier.pop_batch(1).await?;
                if state.window.is_empty() {
                    break;
                }
            }

            if !self.strategy.should_continue(&state.stats()) {
                break;
            }
            if state.pages.len() >= plan.max_pages {
                break;
            }

            let Some((_index, entry)) = take_selected(self.strategy.as_ref(), &mut state.window) else {
                break;
            };

            if !passes_path_filters(&entry, plan, state) {
                continue;
            }

            // ~keep Picked once per page, here, before robots.txt is even read: the same call
            // ~keep that advances the UA rotation counter is the one whose result both judges
            // ~keep this page's robots decision and is sent on the wire below (crawlberg#483),
            // ~keep mirroring native's `redirect.rs::admits`.
            let parsed_url = url::Url::parse(&entry.url)
                .map_err(|error| CrawlError::other(format!("invalid crawl URL: {error}")))?;
            let agent = self.choose_request_user_agent(&parsed_url);
            let robots = self
                .wasm_robots_outcome_for(&entry.url, &agent, &mut robots_cache)
                .await?;

            // ~keep Only the seed (depth 0) gets the whole-crawl bail-out: a later page whose
            // ~keep origin's robots.txt is unreachable is just refused below, like any other
            // ~keep robots-disallowed page, matching native's `crawl_loop.rs::finish_without_crawling`,
            // ~keep which is reached only for a pre-loop refusal too.
            if entry.depth == 0
                && let Some(reason) = robots.disallow_all_reason()
            {
                return Ok(Some(self.robots_blocked_result(&entry.url, reason).await));
            }

            if !passes_robots(&entry, &robots, state) {
                continue;
            }

            if !self.budget_admits_sequential_page().await {
                break;
            }

            let Some(scrape) = self.scrape_for_sequential_crawl(&entry, state, &agent).await else {
                continue;
            };

            state.note_page_outcome(&entry, &scrape);

            if !self.claims_landed_page(&entry, &scrape).await? {
                continue;
            }

            if self.should_discover_sequentially(&entry, &scrape, plan) {
                self.discover_sequential_links(&scrape, &entry, plan, state).await?;
            }

            let page_url = scrape.final_url.clone();
            let page = Self::scrape_to_crawl_page(
                scrape,
                &page_url,
                entry.original_url.as_deref().unwrap_or(&entry.url),
                entry.depth,
                &plan.base_host,
            );

            let Some(page) = self.content_filter.filter(page).await? else {
                state.urls_filtered += 1;
                continue;
            };

            self.strategy.on_page_processed(&page);
            let _ = self.store.store_crawl_page(&page.url, &page).await;
            self.event_emitter
                .on_page(&crate::traits::PageEvent {
                    url: page.url.clone(),
                    status_code: page.status_code,
                    depth: page.depth,
                })
                .await;

            state.pages.push(page);
        }

        Ok(None)
    }

    /// Whether the page budget admits another fetch.
    async fn budget_admits_sequential_page(&self) -> bool {
        match self.page_budget.check().await {
            Ok(()) => true,
            Err(crate::budget::BudgetError::Exhausted) => {
                tracing::info!(target: "crawlberg.budget", "page budget exhausted");
                false
            }
            Err(crate::budget::BudgetError::Backend(msg)) => {
                // ~keep Degraded, not data loss: the crawl still returns whatever pages
                // ~keep were already fetched, so this belongs at WARN, not ERROR.
                tracing::warn!(target: "crawlberg.budget", error = %msg, "budget backend error; treating as exhausted");
                false
            }
        }
    }

    /// Scrape one entry, reporting a failure and returning `None` rather than aborting.
    async fn scrape_for_sequential_crawl(
        &self,
        entry: &FrontierEntry,
        state: &mut SequentialState,
        agent: &str,
    ) -> Option<ScrapeResult> {
        // ~keep `agent` is the pick `drive_sequential_loop` already judged this page's robots.txt
        // ~keep for; pinning it here makes the fetch send that same agent (crawlberg#483).
        match self.scrape_in_scope(&entry.url, Some(agent)).await {
            Ok(scrape) => Some(scrape),
            Err(e) => {
                state.pages_failed += 1;
                state.record_waf_block(&e);
                let error_msg = e.to_string();
                self.event_emitter
                    .on_error(&crate::traits::ErrorEvent {
                        url: entry.url.clone(),
                        error: error_msg.clone(),
                    })
                    .await;
                let _ = self.store.store_error(&entry.url, &e).await;
                if entry.depth == 0 {
                    state.crawl_error = Some(error_msg);
                }
                None
            }
        }
    }

    /// Whether the page `entry` landed on is this entry's page to report.
    ///
    /// ~keep The fetch follows a redirect by itself, so the loop learns where it landed only
    /// ~keep afterwards. The landed address then makes the claim a redirect hop makes in the
    /// ~keep native loop, with the same [`ChainClaim`]: a page that another entry holds is
    /// ~keep dropped here, and a page nobody holds is marked, so a later link to it is not
    /// ~keep fetched again. Without it a folder linked as `/docs` and as `/docs/`, where the
    /// ~keep first redirects to the second, is reported twice.
    async fn claims_landed_page(&self, entry: &FrontierEntry, scrape: &ScrapeResult) -> Result<bool, CrawlError> {
        let mut chain = ChainClaim::default();
        let frontier = self.frontier.as_ref();
        let include_query = self.config.dedup_include_query;
        chain.admits(frontier, include_query, &entry.url, false).await?;
        chain.admits(frontier, include_query, &scrape.final_url, true).await
    }

    /// Whether this page's links are followed at all. A `nofollow` page's links are not,
    /// when the crawl respects robots.
    fn should_discover_sequentially(
        &self,
        entry: &FrontierEntry,
        scrape: &ScrapeResult,
        plan: &SequentialPlan,
    ) -> bool {
        let in_doc_context = entry.doc_depth > 0;
        let page_is_skipped = scrape.was_skipped || scrape.is_pdf;
        let is_soft_error =
            self.config.soft_http_errors && scrape.status_code >= reqwest::StatusCode::BAD_REQUEST.as_u16();
        entry.depth < plan.max_depth
            && !page_is_skipped
            && !is_soft_error
            && (!in_doc_context || self.config.follow_document_urls)
            && !(self.config.respect_robots_txt && scrape.nofollow_detected)
    }

    /// Enqueue the eligible links of one page, up to the per-page cap.
    async fn discover_sequential_links(
        &self,
        scrape: &ScrapeResult,
        entry: &FrontierEntry,
        plan: &SequentialPlan,
        state: &mut SequentialState,
    ) -> Result<(), CrawlError> {
        // ~keep A single page can carry unbounded link fan-out (e.g. a sitemap-like page
        // ~keep with a million anchors); cap per-page discovery so one page cannot blow
        // ~keep up frontier memory in a single iteration.
        // ~keep Mirrors the native crawl_loop: `max_links_per_page` is user-settable and
        // ~keep the constant is only the fallback. Hardcoding it here silently ignored the
        // ~keep caller's setting on wasm, which native honours.
        let link_cap = self.config.max_links_per_page.unwrap_or(DEFAULT_MAX_LINKS_PER_PAGE);
        // ~keep Counts links actually *enqueued*, exactly as the native loop counts
        // accepted candidates. Taking the first `link_cap` raw anchors instead would
        // let a run of external or already-seen links exhaust the budget and hide
        // eligible internal links sitting behind them — a page whose first 10,000
        // anchors are outbound would discover nothing at all on wasm and everything
        // on native.
        let mut enqueued_from_page = 0usize;

        for link in &scrape.links {
            if enqueued_from_page >= link_cap {
                tracing::warn!(
                    target: "crawlberg.frontier",
                    url = %crate::net::redact::redact_url_for_span(&entry.url),
                    link_count = scrape.links.len(),
                    cap = link_cap,
                    "page link fan-out exceeds cap, truncating discovered links"
                );
                break;
            }

            let link_url = crate::normalize::strip_fragment(&link.url);
            // ~keep Stripped before scope, dedup, and enqueue, matching the native loop's
            // `collect_link_candidates`: the frontier entry stored here is fetched and
            // reported as-is, not just keyed on a separately-stripped copy.
            let link_url = if self.config.strip_tracking_params {
                crate::normalize::strip_tracking_params(&link_url, &self.config.tracking_params)
            } else {
                link_url
            };
            let scope_policy = LinkScopePolicy {
                follow_document_urls: self.config.follow_document_urls,
                document_url_depth: self.config.document_url_depth,
                allow_subdomains: self.config.allow_subdomains,
                stay_on_domain: self.config.stay_on_domain,
                base_host: &plan.base_host,
                base_host_suffix: &plan.base_host_suffix,
            };
            if !link_in_scope(link, &link_url, entry.doc_depth, &scope_policy) {
                continue;
            }

            let is_doc_link = link.link_type == LinkType::Document;
            if self
                .enqueue_discovered_link(&link_url, &link.original_url, is_doc_link, entry, state)
                .await?
            {
                enqueued_from_page += 1;
            }
        }

        Ok(())
    }

    /// Push one discovered link, reporting whether it was new to the frontier.
    async fn enqueue_discovered_link(
        &self,
        link_url: &str,
        original_url: &str,
        is_doc_link: bool,
        entry: &FrontierEntry,
        state: &mut SequentialState,
    ) -> Result<bool, CrawlError> {
        // ~keep Dedup goes through the frontier, not a loop-local set: the frontier
        // owns the queue, so a persistent implementation that survives a restart
        // would otherwise re-enqueue every URL it had already crawled.
        let dedup_key = crate::normalize::normalize_url_for_dedup(link_url, self.config.dedup_include_query);
        if !self.frontier.claim(&dedup_key).await? {
            return Ok(false);
        }
        let child_depth = entry.depth + 1;
        let child_doc_depth: u32 = if is_doc_link { entry.doc_depth + 1 } else { 0 };
        let priority = self.strategy.score_url(link_url, child_depth);
        self.frontier
            .push(FrontierEntry {
                url: link_url.to_owned(),
                original_url: Some(original_url.to_owned()),
                depth: child_depth,
                doc_depth: child_doc_depth,
                priority,
            })
            .await?;
        state.urls_discovered += 1;
        self.event_emitter.on_discovered(link_url, child_depth).await;
        Ok(true)
    }

    /// Emit the terminal events and build the result.
    async fn finish_sequential_crawl(
        &self,
        mut state: SequentialState,
        max_pages: usize,
    ) -> Result<CrawlResult, CrawlError> {
        // ~keep Return the unfetched entry the loop was holding when a limit stopped it, so a
        // persistent or distributed frontier does not lose queued work.
        for entry in std::mem::take(&mut state.window) {
            self.frontier.push(entry).await?;
        }

        let _ = self.store.on_complete(&state.stats()).await;
        self.event_emitter
            .on_complete(&crate::traits::CompleteEvent {
                pages_crawled: state.pages.len(),
            })
            .await;

        if state.pages.len() > max_pages {
            state.pages.truncate(max_pages);
        }

        let stayed_on_domain = state.pages.iter().all(|p| p.stayed_on_domain);
        let mut result = CrawlResult::new(CrawlOutcome {
            pages: state.pages,
            final_url: state.final_url,
            redirect_count: state.redirect_count,
            was_skipped: state.was_skipped,
            error: state.crawl_error,
            cookies: Vec::new(),
            stayed_on_domain,
        });
        result.waf_block = state.waf_block;
        Ok(result)
    }
}

#[cfg(target_arch = "wasm32")]
impl CrawlEngine {
    /// Crawl a website starting from `url`.
    ///
    /// See [`CrawlEngine::crawl_sequential`] for the loop this delegates to.
    pub async fn crawl(&self, url: &str) -> Result<CrawlResult, CrawlError> {
        let (engine, seed) = self.admit(url)?;
        engine.crawl_seed(&seed).await
    }

    /// Crawl an admitted seed URL. See [`CrawlEngine::crawl`].
    #[tracing::instrument(name = "crawl.engine.crawl", skip_all, fields(url.full = tracing::field::Empty))]
    async fn crawl_seed(&self, seed: &super::SeedUrl) -> Result<CrawlResult, CrawlError> {
        self.crawl_sequential(seed).await
    }

    /// Scrape multiple URLs sequentially (no concurrency on wasm).
    ///
    /// Each result is paired with its admitted URL.
    #[tracing::instrument(name = "crawl.engine.batch_scrape", skip(self, urls), fields(url_count = urls.len()))]
    pub async fn batch_scrape(&self, urls: &[&str]) -> Vec<(String, Result<ScrapeResult, CrawlError>)> {
        let mut results = Vec::with_capacity(urls.len());
        for url in urls {
            results.push(match self.admit(url) {
                Ok((engine, seed)) => (seed.as_str().to_owned(), engine.scrape_seed(&seed).await),
                Err(e) => (super::admission::admission_key(url, None), Err(e)),
            });
        }
        results
    }

    /// Crawl multiple seed URLs sequentially (no concurrency on wasm).
    ///
    /// Each result is paired with its admitted URL.
    #[tracing::instrument(name = "crawl.engine.batch", skip(self, urls), fields(crawl.seed_count = urls.len()))]
    pub async fn batch_crawl(&self, urls: &[&str]) -> Vec<(String, Result<CrawlResult, CrawlError>)> {
        let mut results = Vec::with_capacity(urls.len());
        for url in urls {
            results.push(match self.admit(url) {
                Ok((engine, seed)) => (seed.as_str().to_owned(), engine.crawl_seed(&seed).await),
                Err(e) => (super::admission::admission_key(url, None), Err(e)),
            });
        }
        results
    }
}

/// The crawl-wide inputs the sequential loop reads but never changes.
struct SequentialPlan {
    base_host: String,
    base_host_suffix: String,
    max_depth: usize,
    max_pages: usize,
    exclude_regexes: Vec<crate::helpers::PathPattern>,
    include_regexes: Vec<crate::helpers::PathPattern>,
    target: crate::helpers::PathPatternTarget,
}

impl SequentialPlan {
    fn new(url: &str, config: &CrawlConfig) -> Result<Self, CrawlError> {
        let parsed_seed = url::Url::parse(url).map_err(|e| CrawlError::other(format!("invalid URL: {e}")))?;
        let base_host = parsed_seed.host_str().unwrap_or("").to_owned();
        Ok(Self {
            base_host_suffix: format!(".{base_host}"),
            base_host,
            max_depth: config.max_depth.unwrap_or(usize::MAX),
            max_pages: config.max_pages.unwrap_or(usize::MAX),
            exclude_regexes: crate::helpers::compile_regexes(&config.exclude_paths)?,
            include_regexes: crate::helpers::compile_regexes(&config.include_paths)?,
            target: crate::helpers::PathPatternTarget::from_config(config),
        })
    }
}

/// The state one sequential crawl accumulates.
struct SequentialState {
    /// ~keep One page is fetched at a time here, so the window holds a single entry and is
    /// refilled when empty: the frontier's own ordering is therefore the visit order
    /// exactly, which is what makes InMemoryFrontier breadth-first and LifoFrontier
    /// depth-first on this path too.
    window: Vec<FrontierEntry>,
    pages: Vec<CrawlPageResult>,
    redirect_count: usize,
    was_skipped: bool,
    pages_failed: usize,
    urls_discovered: usize,
    urls_filtered: usize,
    crawl_error: Option<String>,
    final_url: String,
    waf_block: Option<WafBlockDetails>,
}

impl SequentialState {
    fn new(seed_url: &str) -> Self {
        Self {
            window: Vec::with_capacity(1),
            pages: Vec::new(),
            redirect_count: 0,
            was_skipped: false,
            pages_failed: 0,
            urls_discovered: 0,
            urls_filtered: 0,
            crawl_error: None,
            final_url: seed_url.to_owned(),
            waf_block: None,
        }
    }

    fn record_waf_block(&mut self, error: &CrawlError) {
        if self.waf_block.is_none()
            && let CrawlError::WafBlocked {
                vendor, status, body, ..
            } = error
        {
            self.waf_block = Some(WafBlockDetails {
                vendor: vendor.clone(),
                status: *status,
                body_prefix: body.clone(),
            });
        }
    }

    fn stats(&self) -> CrawlStats {
        CrawlStats {
            pages_crawled: self.pages.len(),
            pages_failed: self.pages_failed,
            urls_discovered: self.urls_discovered,
            urls_filtered: self.urls_filtered,
            elapsed: std::time::Duration::ZERO,
        }
    }

    /// Record what a fetched page says about the crawl as a whole.
    fn note_page_outcome(&mut self, entry: &FrontierEntry, scrape: &ScrapeResult) {
        if entry.depth == 0 {
            self.final_url = scrape.final_url.clone();
            if scrape.final_url != entry.url {
                self.redirect_count += 1;
            }
        }
        if scrape.was_skipped || scrape.is_pdf {
            self.was_skipped = true;
        }
    }
}

/// Whether `entry` survives `exclude_paths`/`include_paths`, counting it if it does not.
///
/// ~keep An entry whose URL does not parse is admitted: the original loop applied these
/// ~keep rules only inside `if let Ok(parsed)`, letting the fetch report the failure.
///
/// ~keep Checked before robots.txt is even fetched, and before this page's agent is picked:
/// ~keep an excluded URL should not cost its origin a robots.txt request, or a rotation tick,
/// ~keep either -- the same ordering native's `redirect.rs::admits` uses, for the same reason
/// ~keep (see its `filtered_by_path_patterns` comment).
fn passes_path_filters(entry: &FrontierEntry, plan: &SequentialPlan, state: &mut SequentialState) -> bool {
    let Ok(parsed) = url::Url::parse(&entry.url) else {
        return true;
    };

    // ~keep Both `include_paths` and `exclude_paths` are exempt at depth 0 (the seed),
    // ~keep mirroring the native loop's `should_fetch_url` (crawlberg#773).
    entry.depth == 0
        || crate::helpers::passes_path_patterns(
            &parsed,
            &plan.exclude_regexes,
            &plan.include_regexes,
            true,
            plan.target,
            &mut state.urls_filtered,
        )
}

/// Whether `robots` -- already judged for the agent this page's fetch will send -- admits
/// `entry.url`'s path.
fn passes_robots(entry: &FrontierEntry, robots: &crate::helpers::RobotsOutcome, state: &mut SequentialState) -> bool {
    let Ok(parsed) = url::Url::parse(&entry.url) else {
        return true;
    };
    if !robots.allows(parsed.path()) {
        state.urls_filtered += 1;
        return false;
    }
    true
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "wasm_crawl_tests.rs"]
mod tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "original_url_tests.rs"]
mod original_url_tests;
