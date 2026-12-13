//! Core crawl loop implementation.
//!
//! This module contains the internal crawl orchestration logic used by
//! [`CrawlEngine::crawl`] and [`CrawlEngine::crawl_stream`].

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::helpers::PathPattern;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

use opentelemetry::KeyValue;

use crate::error::CrawlError;
use crate::helpers::{RobotsOutcome, compile_regexes};
use crate::html::{is_binary_url, is_pdf_url};
use crate::http::{build_client, result_cookies_from_hashmap};
use crate::normalize::normalize_url_for_dedup;
use crate::telemetry::attributes::{
    CRAWL_ALLOWED, CRAWL_BROWSER_MODE, CRAWL_DEPTH, CRAWL_FRONTIER_SIZE, CRAWL_HOST, CRAWL_MAX_DEPTH, CRAWL_MAX_PAGES,
    CRAWL_PAGES_COMPLETED, CRAWL_SEED_COUNT, CRAWL_STRATEGY, URL_DOMAIN,
};
use crate::telemetry::metrics::registry;
use crate::traits::*;
use crate::types::*;

use super::CrawlEngine;
use super::continuation::{Continuation, ContinuationStep, Waiting};
use super::crawl_state::{
    CrawlState, FetchOutcome, FetchResult, FetchedBody, LoopContext, blocking_extract_page, receiver_closed,
    receiver_gone,
};
use super::host_turn::{HostGrant, HostJob, HostTurns, TurnError};
use super::redirect::{PolicyRefusal, RedirectOutcome, RedirectPolicy, RedirectResolution, follow_redirects, url_host};
use super::redirect::{RedirectCursor, RedirectPolicyState, RedirectStep};
use futures::FutureExt;

/// Map [`BrowserMode`] to a stable string label for telemetry.
fn browser_mode_label(mode: &BrowserMode) -> &'static str {
    match mode {
        BrowserMode::Auto => "auto",
        BrowserMode::Always => "always",
        BrowserMode::Never => "never",
        BrowserMode::Stealth => "stealth",
    }
}

/// Map [`EscalationStrategy`] to a stable string label for telemetry.
fn escalation_strategy_label(strategy: EscalationStrategy) -> &'static str {
    match strategy {
        EscalationStrategy::None => "none",
        EscalationStrategy::BrowserOnly => "browser_only",
        EscalationStrategy::BypassFirst => "bypass_first",
        EscalationStrategy::BypassOnly => "bypass_only",
        EscalationStrategy::BypassThenBrowser => "bypass_then_browser",
    }
}

/// Default concurrency limit when `max_concurrent` is not set.
const DEFAULT_MAX_CONCURRENT: usize = 10;

/// Drop the entry for a fetch that has reported back, so only genuinely running URLs remain.
fn retire_in_flight(in_flight: &mut Vec<FrontierEntry>, url: &str) {
    if let Some(position) = in_flight.iter().position(|entry| entry.url == url) {
        in_flight.swap_remove(position);
    }
}

enum WorkActivity {
    Cancelled,
    Ready(Option<Arc<super::cooperative::ActivityGuard>>),
}

/// Seed-derived limits and host scope, fixed for the lifetime of one crawl.
///
/// ~keep Grouped rather than derived inline so `crawl_with_sender` stays inside the 80-line
/// function limit; these five always travel together and none of them changes once the loop
/// starts.
struct CrawlBounds {
    base_host: String,
    base_host_suffix: String,
    max_depth: usize,
    max_pages: usize,
    max_redirects: usize,
}

impl CrawlBounds {
    fn resolve(config: &CrawlConfig, seed_url: &str) -> Result<Self, CrawlError> {
        let parsed = Url::parse(seed_url).map_err(|e| CrawlError::other(format!("invalid URL: {e}")))?;
        let base_host = parsed.host_str().unwrap_or("").to_owned();
        Ok(Self {
            base_host_suffix: format!(".{base_host}"),
            base_host,
            max_depth: config.max_depth.unwrap_or(usize::MAX),
            max_pages: config.max_pages.unwrap_or(usize::MAX),
            max_redirects: config.max_redirects,
        })
    }
}

impl CrawlEngine {
    async fn work_activity(
        &self,
        tx: &Option<tokio::sync::mpsc::Sender<CrawlEvent>>,
    ) -> Result<WorkActivity, CrawlError> {
        let Some(schedule) = &self.crawl_schedule else {
            return Ok(WorkActivity::Ready(None));
        };
        tokio::select! {
            biased;
            () = receiver_closed(tx) => Ok(WorkActivity::Cancelled),
            activity = schedule.activity() => activity.map(|activity| WorkActivity::Ready(Some(activity))),
        }
    }

    /// Internal crawl implementation that uses the engine's trait objects.
    ///
    /// When `tx` is `Some`, each page is sent through the channel as it is processed
    /// so that callers can consume results incrementally via [`crawl_stream`](Self::crawl_stream).
    pub(crate) async fn crawl_with_sender(
        &self,
        seed: &super::SeedUrl,
        tx: Option<tokio::sync::mpsc::Sender<CrawlEvent>>,
    ) -> Result<CrawlResult, CrawlError> {
        let original_url = seed.as_str().to_owned();
        let seed_url = crate::helpers::strip_seed_tracking_params(&self.config, seed.as_str());
        let client = build_client(&self.config)?;
        let bounds = CrawlBounds::resolve(&self.config, &seed_url)?;

        self.emit_crawl_start_span();

        let capacity = bounds.max_pages.min(1024);
        let is_streaming = tx.is_some();
        let mut state = CrawlState::new(capacity, is_streaming);
        let start_time = Instant::now();

        // ~keep `Arc` rather than `Vec`: every spawned frontier fetch builds its own
        // ~keep task-local `RedirectPolicy` (see `spawn_prepared_hop`) and needs a cheap,
        // ~keep `'static` clone of these lists to do it.
        let exclude_regexes: Arc<[PathPattern]> = compile_regexes(&self.config.exclude_paths)?.into();
        let include_regexes: Arc<[PathPattern]> = compile_regexes(&self.config.include_paths)?.into();

        // ~keep robots.txt is read before anything goes on the wire, and the policy travels
        // into the redirect resolution below rather than bracketing it. A redirect can leave
        // the seed's robots.txt scope (scheme, host and port), and reading the new origin's
        // file after the chain has already been fetched asks the question one request late.
        let mut policy = RedirectPolicy::new(self, &client, exclude_regexes.as_ref(), include_regexes.as_ref());
        policy.exempt_chain_start_from_exclude = true;
        // ~keep A stream dropped while the seed is still resolving abandons it here, so its
        // ~keep retries and redirect hops stop with it; the loop below watches the same drop.
        let seed = tokio::select! {
            biased;
            () = receiver_closed(&tx) => return Ok(self.finish_without_crawling(state, seed_url, &tx).await),
            seed = self.resolve_initial_redirects(&seed_url, bounds.max_redirects, &mut state, &mut policy) => seed,
        };
        state.urls_filtered += policy.urls_filtered;

        let (seed, final_url) = match seed {
            Ok(seed) => seed,
            Err(refusal) => {
                let (refused_url, reason) = refusal.into_parts();
                state.was_skipped = reason.is_some();
                state.error = reason;
                return Ok(self.finish_without_crawling(state, refused_url, &tx).await);
            }
        };
        let robots = policy.into_outcome();
        if state.error.is_some() {
            return Ok(self.finish_without_crawling(state, final_url, &tx).await);
        }
        let Some(seed) = seed else {
            return Ok(self.finish_without_crawling(state, final_url, &tx).await);
        };

        self.seed_frontier(&final_url, &original_url, &mut state).await?;

        // ~keep The seed keeps flowing through the frontier and the loop so that budget,
        // streaming, max_pages and filter accounting stay in exactly one place; only its
        // *fetch* is skipped, by handing the loop the response we already have.
        let mut preloaded = Some(seed);

        let context = LoopContext {
            exclude_regexes: Arc::clone(&exclude_regexes),
            include_regexes: Arc::clone(&include_regexes),
            robots: &robots,
            base_host: &bounds.base_host,
            base_host_suffix: &bounds.base_host_suffix,
            max_depth: bounds.max_depth,
            max_pages: bounds.max_pages,
            start_time,
            tx: &tx,
        };
        let mut traversal = self.clone();
        if let Some(schedule) = &self.crawl_schedule {
            schedule.finish_parent();
            if let Some(limiter) = &schedule.base_limiter {
                traversal.rate_limiter = limiter.clone();
            }
            #[cfg(any(feature = "browser-chromiumoxide", feature = "browser-native"))]
            if let Some(limiter) = &schedule.browser_base_limiter {
                traversal.browser_rate_limiter = limiter.clone();
            }
        }
        traversal.run_crawl_loop(&mut state, &mut preloaded, &context).await?;

        Ok(self.finish_crawl(state, final_url, &context).await)
    }

    /// ~keep EnteredSpan is !Send, so job-start spans must be entered and dropped before any `.await`.
    fn emit_crawl_start_span(&self) {
        let strategy = self.config.dispatch.as_ref().map(|d| d.strategy).unwrap_or_default();
        let _engine_span = tracing::info_span!(
            "crawl.engine.start",
            { CRAWL_SEED_COUNT } = 1_i64,
            { CRAWL_MAX_DEPTH } = self.config.max_depth.map(|d| d as i64).unwrap_or(-1_i64),
            { CRAWL_MAX_PAGES } = self.config.max_pages.map(|p| p as i64).unwrap_or(-1_i64),
            { CRAWL_STRATEGY } = escalation_strategy_label(strategy),
            { CRAWL_BROWSER_MODE } = browser_mode_label(&self.config.browser.mode),
        )
        .entered();
    }

    /// Put the resolved seed on the frontier as the depth-0 entry, marking it seen first.
    async fn seed_frontier(
        &self,
        final_url: &str,
        original_url: &str,
        state: &mut CrawlState,
    ) -> Result<(), CrawlError> {
        let dedup_key = normalize_url_for_dedup(final_url, self.config.dedup_include_query);
        self.frontier.mark_seen(&dedup_key).await?;
        self.push_to_frontier(
            FrontierEntry {
                url: final_url.to_owned(),
                original_url: Some(original_url.to_owned()),
                depth: 0,
                doc_depth: 0,
                priority: 1.0,
            },
            state,
        )
        .await
    }

    /// Emit the terminal events for a completed crawl and build its result.
    async fn finish_crawl(&self, mut state: CrawlState, final_url: String, context: &LoopContext<'_>) -> CrawlResult {
        if state.pages.len() > context.max_pages {
            state.pages.truncate(context.max_pages);
        }

        let pages_processed = state.pages_processed();
        let _ = self.store.on_complete(&crawl_stats(&state, context.start_time)).await;
        self.event_emitter
            .on_complete(&CompleteEvent {
                pages_crawled: pages_processed,
            })
            .await;

        if let Some(sender) = context.tx {
            let complete_event = CrawlEvent::Complete {
                pages_crawled: pages_processed,
            };
            let _ = sender.send(complete_event.clone()).await;
            if let Some(ref sink) = self.event_sink {
                sink.emit(complete_event).await;
            }
        } else if let Some(ref sink) = self.event_sink {
            sink.emit(CrawlEvent::Complete {
                pages_crawled: pages_processed,
            })
            .await;
        }

        let mut seen_cookies: HashSet<(String, Option<String>, Option<String>)> = HashSet::new();
        state
            .all_cookies
            .retain(|c| seen_cookies.insert((c.name.clone(), c.domain.clone(), c.path.clone())));

        state.into_result(final_url)
    }

    /// Emit the terminal events for a crawl that never entered the loop, and build its result.
    ///
    /// ~keep Extracted so every pre-loop bail-out -- robots unreachable, seed disallowed,
    /// seed network failure, seed HTTP error -- reports through one path.
    async fn finish_without_crawling(
        &self,
        state: CrawlState,
        final_url: String,
        tx: &Option<tokio::sync::mpsc::Sender<CrawlEvent>>,
    ) -> CrawlResult {
        if let Some(ref error_msg) = state.error {
            let error_event = CrawlEvent::Error {
                url: final_url.clone(),
                error: error_msg.clone(),
            };
            if let Some(sender) = tx {
                let _ = sender.send(error_event.clone()).await;
            }
            if let Some(ref sink) = self.event_sink {
                sink.emit(error_event).await;
            }
            // ~keep `EventSink` and `EventEmitter` are separate traits on separate engine
            // ~keep fields; emitting to the sink does not reach an emitter. Every bail-out
            // ~keep routed through here skipped the emitter entirely, so a consumer built on
            // ~keep callbacks saw nothing at all for a seed failure -- and since 1.6.1 this
            // ~keep path also serves "robots.txt unreachable" and "seed disallowed", so an
            // ~keep origin with a 5xx robots.txt went completely silent on that channel.
            self.event_emitter
                .on_error(&ErrorEvent {
                    url: final_url.clone(),
                    error: error_msg.clone(),
                })
                .await;
        }
        let complete_event = CrawlEvent::Complete { pages_crawled: 0 };
        if let Some(sender) = tx {
            let _ = sender.send(complete_event.clone()).await;
        }
        if let Some(ref sink) = self.event_sink {
            sink.emit(complete_event).await;
        }
        // ~keep Missing alongside `on_error`: without it a callback consumer sees neither a
        // ~keep failure nor a completion, which reads as a hung crawl rather than a failed one.
        self.event_emitter
            .on_complete(&CompleteEvent { pages_crawled: 0 })
            .await;
        state.into_result(final_url)
    }

    /// Clone this engine, lifting `max_body_size` to `document_max_size` for document-shaped URLs.
    ///
    /// ~keep `http::read_body_bounded` is the only place that bounds the network read, and it
    /// is driven by `http::effective_max_body_size`, which falls back to a 100 MiB ceiling.
    /// When `download_documents` is on (its default) and the URL looks like a document, lift
    /// the clone's `max_body_size` to `document_max_size` so a large PDF/DOCX/etc. is never
    /// fully materialized in memory. Scoped to document-shaped URLs (rather than every
    /// request) so an explicit `max_body_size` -- or a plain large HTML page -- keeps today's
    /// behavior; `self.config` is untouched.
    ///
    /// ~keep Applied to the seed's redirect chain as well as to each loop entry: the seed's
    /// response is now reused rather than refetched, so bounding it only inside the loop
    /// would leave a document seed unbounded.
    pub(super) fn clone_for_url(&self, url: &str) -> Self {
        let mut engine = self.clone();
        if engine.config.download_documents
            && engine.config.max_body_size.is_none()
            && (is_binary_url(url) || is_pdf_url(url))
        {
            engine.config.max_body_size = Some(
                engine
                    .config
                    .document_max_size
                    .unwrap_or(crate::document::DEFAULT_DOCUMENT_MAX_SIZE),
            );
        }
        engine
    }

    /// Publish any `Crawl-delay` from robots.txt to the per-domain rate limiter.
    pub(super) async fn apply_crawl_delay(&self, robots: &RobotsOutcome, parsed: &Url) -> Result<(), CrawlError> {
        if let Some(rules) = robots.rules()
            && let Some(delay) = rules.crawl_delay
            && let Some(domain) = parsed.host_str()
        {
            self.rate_limiter
                .set_crawl_delay(domain, Duration::from_secs(delay))
                .await?;
        }
        Ok(())
    }

    /// Follow HTTP, Refresh header, and meta refresh redirects until a final page is reached.
    ///
    /// Delegates to [`follow_redirects`] and maps any `CrawlError` into `state.error`,
    /// preserving the original string so that callers detect errors via `state.error.is_some()`.
    ///
    /// ~keep Returns the whole [`RedirectOutcome`], including `final_response`. It used to
    /// return only the final URL and drop the response, which is what made the crawl loop
    /// fetch the seed a second time.
    /// ~keep A missing outcome retains the failed chain's final URL, with `state.error` carrying
    /// ~keep the reason. `Err` is a policy refusal before the refused URL is requested.
    async fn resolve_initial_redirects(
        &self,
        url: &str,
        max_redirects: usize,
        state: &mut CrawlState,
        policy: &mut RedirectPolicy<'_>,
    ) -> Result<(Option<RedirectOutcome>, String), PolicyRefusal> {
        let mut final_url = url.to_owned();
        let resolution = match follow_redirects(self, url, max_redirects, Some(policy), None, self.crawl_hop()).await {
            Ok(RedirectResolution::Refused {
                refusal,
                redirect_count,
                intermediate_headers,
            }) => {
                // ~keep A refusal still happened after real hops: keep what they produced so
                // ~keep the reported result matches what the crawl actually did.
                if self.config.cookies_enabled {
                    for (hop, headers) in &intermediate_headers {
                        state.all_cookies.extend(result_cookies_from_hashmap(hop, headers));
                    }
                }
                state.redirect_count = redirect_count;
                return Err(refusal);
            }
            Ok(RedirectResolution::Fetched(outcome)) => Ok(*outcome),
            Err(failure) => {
                final_url = failure.final_url;
                state.redirect_count = failure.redirect_count;
                Err(failure.error)
            }
        };
        let outcome = match resolution {
            Ok(outcome) => {
                final_url = outcome.final_url.clone();
                if self.config.cookies_enabled {
                    for (hop, headers) in &outcome.intermediate_headers {
                        state.all_cookies.extend(result_cookies_from_hashmap(hop, headers));
                    }
                    state.all_cookies.extend(result_cookies_from_hashmap(
                        &outcome.final_url,
                        &outcome.final_response.headers,
                    ));
                }
                state.redirect_count = outcome.redirect_count;
                if outcome.redirect_count > 0
                    && redirected_status_error(&self.config, outcome.final_response.status, &outcome.final_url)
                        .is_some()
                {
                    state.error = Some(format!("HTTP {}", outcome.final_response.status));
                }
                Some(outcome)
            }
            Err(e) => {
                state.record_waf_block(&e);
                state.error = Some(format!("{e}"));
                None
            }
        };
        Ok((outcome, final_url))
    }

    /// Push one entry onto the frontier, wrapping any backend failure with the URL.
    pub(super) async fn push_to_frontier(
        &self,
        entry: FrontierEntry,
        state: &mut CrawlState,
    ) -> Result<(), CrawlError> {
        debug_assert!(
            !crate::net::userinfo::str_has_userinfo(&entry.url),
            "a URL reaching the frontier never carries userinfo"
        );
        let url = entry.url.clone();
        self.frontier
            .push(entry)
            .await
            .map_err(|e| CrawlError::other_with_source(format!("pushing {url} onto the crawl frontier failed"), e))?;
        state.frontier_pending += 1;
        Ok(())
    }

    /// Top up `window` from the frontier.
    ///
    /// Returns `false` when the frontier yielded fewer entries than asked for, i.e. it is
    /// empty until discovery pushes again. A short batch is the emptiness signal, so the
    /// loop never has to call the async `Frontier::len`/`is_empty` on the hot path.
    async fn refill_window(
        &self,
        window: &mut Vec<FrontierEntry>,
        capacity: usize,
        state: &mut CrawlState,
        blocked_hosts: &[String],
    ) -> Result<(bool, bool), CrawlError> {
        let wanted = capacity.saturating_sub(window.len());
        if wanted == 0 {
            return Ok((true, true));
        }

        let (host_aware, popped) = match self.frontier.pop_batch_excluding_hosts(wanted, blocked_hosts).await? {
            Some(entries) => (true, entries),
            None => (
                false,
                self.frontier.pop_batch(wanted).await.map_err(|e| {
                    CrawlError::other_with_source("refilling the crawl window from the frontier failed", e)
                })?,
            ),
        };

        state.frontier_pending = state.frontier_pending.saturating_sub(popped.len());
        let filled = popped.len();
        window.extend(popped);
        Ok((filled == wanted, host_aware))
    }

    /// Return unprocessed window entries to the frontier so a persistent or distributed
    /// frontier does not lose the work when the loop stops early.
    async fn spill_window(&self, window: &mut Vec<FrontierEntry>, state: &mut CrawlState) -> Result<(), CrawlError> {
        for entry in std::mem::take(window) {
            self.push_to_frontier(entry, state).await?;
        }
        Ok(())
    }

    /// Main crawl loop. Owns the selection window and returns it to the frontier on every
    /// exit path, including the error ones.
    async fn run_crawl_loop(
        &self,
        state: &mut CrawlState,
        preloaded: &mut Option<RedirectOutcome>,
        context: &LoopContext<'_>,
    ) -> Result<(), CrawlError> {
        let max_concurrent = self.config.max_concurrent.unwrap_or(DEFAULT_MAX_CONCURRENT);
        let mut window: Vec<FrontierEntry> = Vec::with_capacity(max_concurrent);
        let mut in_flight: Vec<FrontierEntry> = Vec::with_capacity(max_concurrent);

        let outcome = self
            .drive_crawl_loop(state, &mut window, &mut in_flight, preloaded, context)
            .await;

        // ~keep In-flight entries first: they were selected before anything left in the window,
        // so returning them ahead of it keeps the frontier's ordering closest to the order the
        // crawl would have used had it continued.
        window.splice(0..0, in_flight.drain(..));

        let spilled = self.spill_window(&mut window, state).await;
        match (outcome, spilled) {
            (Err(loop_error), Err(spill_error)) => {
                // ~keep The loop error is the cause the caller needs; the spill failure only
                // means a persistent frontier lost queued URLs. Log it rather than let it
                // mask the primary failure.
                tracing::warn!(
                    error = %spill_error,
                    "returning unprocessed frontier entries failed while the crawl was already failing"
                );
                Err(loop_error)
            }
            (Err(loop_error), Ok(())) => Err(loop_error),
            (Ok(()), spilled) => spilled,
        }
    }

    /// Drive the crawl: refill the window, spawn fetches, process results, discover links.
    async fn drive_crawl_loop(
        &self,
        state: &mut CrawlState,
        window: &mut Vec<FrontierEntry>,
        in_flight: &mut Vec<FrontierEntry>,
        preloaded: &mut Option<RedirectOutcome>,
        context: &LoopContext<'_>,
    ) -> Result<(), CrawlError> {
        let max_concurrent = self.config.max_concurrent.unwrap_or(DEFAULT_MAX_CONCURRENT);
        let mut drive = LoopDrive::new(
            window,
            in_flight,
            max_concurrent,
            self.scheduling_limiter(),
            self.crawl_schedule.clone(),
        );
        let mut cancelled = false;

        while !cancelled && !receiver_gone(context.tx) {
            self.spawn_pending_fetches(&mut drive, state, preloaded, context)
                .await?;

            if drive.join_set.is_empty() && drive.host_turns.is_empty() && drive.prepare_backlog.is_empty() {
                // ~keep A short `pop_batch` is the cheap emptiness signal, but a queue-backed
                // frontier may legitimately under-deliver while still holding work (SQS short
                // polling returns 0-N messages from a non-empty queue). Before concluding the
                // crawl, confirm with `is_empty`. Once per completed fetch at most, so a
                // frontier that reports non-empty but never yields cannot spin the loop.
                if drive.window.is_empty() && !drive.drain_confirmed && !self.frontier.is_empty().await? {
                    drive.drain_confirmed = true;
                    drive.frontier_may_have_entries = true;
                    continue;
                }
                break;
            }

            // ~keep A dropped receiver ends the loop here rather than at the next page send: a
            // ~keep failed fetch's error event ignores its failed send, so a run of failures kept
            // ~keep the crawl starting requests nobody would read. Leaving the loop drops `drive`,
            // ~keep whose `JoinSet` aborts the fetches still in flight, retries included.
            tokio::select! {
                biased;
                () = receiver_closed(context.tx) => break,
                turn = drive.host_turns.next(), if drive.join_set.len() < max_concurrent && !drive.host_turns.is_empty() => {
                    if let Some((_, hop, grant)) = turn {
                        self.start_granted_hop(&mut drive, hop, grant, context).await?;
                    }
                }
                joined = drive.join_set.join_next(), if !drive.join_set.is_empty() => {
                    let Some(result) = joined else { break; };
                    cancelled = self.absorb_hop_result(result, &mut drive, state, context).await?;
                }
            }

            // ~keep Link discovery on the completed page may have pushed; re-arm the latch so
            // the next refill looks again. Without it a frontier that ran dry once would never
            // be polled after new work arrived.
            drive.frontier_may_have_entries = true;
            drive.drain_confirmed = false;

            if !self.strategy.should_continue(&crawl_stats(state, context.start_time)) {
                break;
            }
        }

        Ok(())
    }

    /// Start fetches until the concurrency window is full, or until nothing more may start.
    ///
    /// Returning early is how this loop signals "stop spawning" — the max-pages ceiling, a
    /// strategy that has had enough, an exhausted page budget and an empty frontier all end
    /// the spawn pass without ending the crawl: fetches already in flight still finish.
    async fn spawn_pending_fetches(
        &self,
        drive: &mut LoopDrive<'_>,
        state: &mut CrawlState,
        preloaded: &mut Option<RedirectOutcome>,
        context: &LoopContext<'_>,
    ) -> Result<(), CrawlError> {
        while drive.join_set.len() < drive.max_concurrent {
            if let Some(hop) = drive.prepare_backlog.pop_front() {
                self.spawn_prepared_hop(drive, hop, context).await?;
                continue;
            }
            if let Some(Some((_, hop, grant))) = drive.host_turns.next().now_or_never() {
                self.start_granted_hop(drive, hop, grant, context).await?;
                continue;
            }

            // ~keep The legacy interface cannot select past blocked hosts. Preserve its
            // original bound on admitted states rather than draining many waiting hosts.
            if !drive.host_selection_supported && drive.in_flight.len() >= drive.max_concurrent {
                return Ok(());
            }

            if drive.frontier_may_have_entries && drive.window.len() < drive.max_concurrent {
                let (may_have_entries, host_aware) = self
                    .refill_window(
                        drive.window,
                        drive.max_concurrent,
                        state,
                        &drive.host_turns.blocked_hosts(),
                    )
                    .await?;
                drive.frontier_may_have_entries = may_have_entries;
                drive.host_selection_supported = host_aware;
            }
            if drive.window.is_empty() {
                return Ok(());
            }

            if state.pages_processed() + drive.in_flight.len() >= context.max_pages {
                return Ok(());
            }

            if !self.strategy.should_continue(&crawl_stats(state, context.start_time)) {
                return Ok(());
            }

            let selected = if drive.host_selection_supported {
                super::take_selected(self.strategy.as_ref(), drive.window)
            } else {
                take_unblocked(self.strategy.as_ref(), drive.window, &drive.host_turns.blocked_hosts())
            };
            let Some((index, entry)) = selected else {
                return Ok(());
            };

            emit_dequeue_span(&entry, drive.window.len(), state);

            if !self.should_fetch_url(&entry, context, &mut state.urls_filtered) {
                continue;
            }

            if !self.budget_admits_another_page().await {
                // ~keep Budget exhaustion pauses the crawl, it does not reject this URL, so the
                // entry goes back where it came from and is spilled to the frontier on exit.
                // A robots/path-filtered entry above is dropped instead: that one was rejected.
                let position = index.min(drive.window.len());
                drive.window.insert(position, entry);
                return Ok(());
            }

            drive.in_flight.push(entry.clone());
            let engine = self.clone_for_url(&entry.url);
            if let Some(outcome) = take_preloaded_response(preloaded, &entry.url) {
                let permit = drive
                    .semaphore
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| CrawlError::other("semaphore closed"))?;
                let activity = match self.work_activity(context.tx).await? {
                    WorkActivity::Cancelled => return Ok(()),
                    WorkActivity::Ready(activity) => activity,
                };
                drive.join_set.spawn(async move {
                    let _permit = permit;
                    let _activity = activity;
                    extract_outcome(engine, entry, outcome, 0)
                        .await
                        .map(CrawlHopResult::Complete)
                });
            } else {
                let hop = CrawlHop {
                    cursor: RedirectCursor::new(&entry.url, self.config.max_redirects),
                    entry,
                    policy: RedirectPolicyState::default(),
                };
                self.spawn_prepared_hop(drive, hop, context).await?;
            }
        }

        Ok(())
    }

    async fn spawn_prepared_hop(
        &self,
        drive: &mut LoopDrive<'_>,
        mut hop: CrawlHop,
        context: &LoopContext<'_>,
    ) -> Result<(), CrawlError> {
        let permit = drive
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| CrawlError::other("semaphore closed"))?;
        let activity = match self.work_activity(context.tx).await? {
            WorkActivity::Cancelled => return Ok(()),
            WorkActivity::Ready(activity) => activity,
        };
        let engine = self.clone_for_url(hop.cursor.url());
        let exclude = Arc::clone(&context.exclude_regexes);
        let include = Arc::clone(&context.include_regexes);
        drive.join_set.spawn(async move {
            let _permit = permit;
            let _activity = activity;
            let client = build_client(&engine.config).map_err(|error| Box::new((hop.entry.clone(), error)))?;
            let mut policy = RedirectPolicy::from_state(&engine, &client, &exclude, &include, hop.policy);
            let refused = hop
                .cursor
                .prepare(&mut policy)
                .await
                .map_err(|error| Box::new((hop.entry.clone(), error)))?;
            if refused.is_some() {
                return Ok(CrawlHopResult::Complete(FetchOutcome::Skipped(hop.entry)));
            }
            hop.policy = policy.into_state();
            Ok(CrawlHopResult::Ready(hop))
        });
        Ok(())
    }

    async fn start_granted_hop(
        &self,
        drive: &mut LoopDrive<'_>,
        work: HopWork,
        grant: Result<HostGrant, TurnError>,
        context: &LoopContext<'_>,
    ) -> Result<(), CrawlError> {
        let permit = drive
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| CrawlError::other("semaphore closed"))?;
        let (grant, base, activity) = match grant {
            Ok(grant) => (Ok(grant.limiter), Some(grant.base), grant.activity),
            Err(error) => (Err(error), None, None),
        };
        let continuation = match work {
            HopWork::Waiting { entry, waiting } => {
                let continuation = waiting.resume(grant, &entry.url).await;
                (entry, continuation)
            }
            HopWork::Ready(hop) => {
                let entry = hop.entry.clone();
                let grant = match grant {
                    Ok(grant) => grant,
                    Err(error) => {
                        let error = error.into_error(&entry.url);
                        drive.join_set.spawn(async move { Err(Box::new((entry, error))) });
                        return Ok(());
                    }
                };
                let engine = self.clone_for_url(hop.cursor.url());
                let exclude = Arc::clone(&context.exclude_regexes);
                let include = Arc::clone(&context.include_regexes);
                let base = base.expect("a granted turn retains its actual limiter");
                let continuation = Continuation::start(url_host(hop.cursor.url()), grant, base, move |routing| {
                    let engine = routing.bind_engine(engine);
                    perform_hop(engine, *hop, exclude, include)
                });
                (entry, continuation)
            }
        };
        drive.join_set.spawn(async move {
            let _permit = permit;
            let _activity = activity;
            let (entry, continuation) = continuation;
            match continuation.advance().await {
                ContinuationStep::Done(result) => result,
                ContinuationStep::Waiting(waiting) => Ok(CrawlHopResult::Waiting(HopWork::Waiting { entry, waiting })),
            }
        });
        Ok(())
    }

    async fn absorb_hop_result(
        &self,
        result: Result<HopOutput, tokio::task::JoinError>,
        drive: &mut LoopDrive<'_>,
        state: &mut CrawlState,
        context: &LoopContext<'_>,
    ) -> Result<bool, CrawlError> {
        match result {
            Ok(Ok(CrawlHopResult::Ready(hop))) => {
                drive.host_turns.push(
                    0,
                    HostJob {
                        host: url_host(hop.cursor.url()),
                        data: HopWork::Ready(Box::new(hop)),
                    },
                );
                Ok(false)
            }
            Ok(Ok(CrawlHopResult::Waiting(work))) => {
                let HopWork::Waiting { waiting, .. } = &work else {
                    unreachable!("a waiting hop contains a continuation");
                };
                let limiter = waiting.limiter.clone();
                drive.host_turns.push_with_limiter(
                    0,
                    HostJob {
                        host: waiting.host.clone(),
                        data: work,
                    },
                    limiter,
                );
                Ok(false)
            }
            Ok(Ok(CrawlHopResult::Continue(hop))) => {
                drive.prepare_backlog.push_back(hop);
                Ok(false)
            }
            Ok(Ok(CrawlHopResult::Complete(outcome))) => {
                self.absorb_fetch_result(Ok(Ok(outcome)), drive, state, context).await
            }
            Ok(Err(error)) => self.absorb_fetch_result(Ok(Err(*error)), drive, state, context).await,
            Err(error) => self.absorb_fetch_result(Err(error), drive, state, context).await,
        }
    }

    /// Whether the page budget still admits another fetch.
    ///
    /// ~keep The budget hook was previously checked only under cfg(wasm32), making it a
    /// silent no-op on every native binding. It is consulted at the point the wasm path
    /// gates: after filtering, before a permit is taken. A `false` stops spawning rather
    /// than cancelling, matching the max_pages ceiling — in-flight fetches still finish.
    async fn budget_admits_another_page(&self) -> bool {
        match self.page_budget.check().await {
            Ok(()) => true,
            Err(crate::budget::BudgetError::Exhausted) => {
                tracing::info!(target: "crawlberg.budget", "page budget exhausted");
                false
            }
            Err(crate::budget::BudgetError::Backend(message)) => {
                // ~keep WARN, not ERROR: the crawl does not fail — it stops spawning and
                // returns the pages already collected. Degraded, not lost. Matches the
                // wasm path's handling of the same condition in engine/mod.rs.
                tracing::warn!(
                    target: "crawlberg.budget",
                    error = %message,
                    "budget backend error; treating as exhausted"
                );
                false
            }
        }
    }

    /// Fold one finished fetch into the crawl, reporting whether it is the one that ends it.
    async fn absorb_fetch_result(
        &self,
        result: Result<Result<FetchOutcome, (FrontierEntry, CrawlError)>, tokio::task::JoinError>,
        drive: &mut LoopDrive<'_>,
        state: &mut CrawlState,
        context: &LoopContext<'_>,
    ) -> Result<bool, CrawlError> {
        let _activity = match self.work_activity(context.tx).await? {
            WorkActivity::Cancelled => return Ok(true),
            WorkActivity::Ready(activity) => activity,
        };
        match result {
            Ok(Ok(FetchOutcome::Fetched(fetch))) => {
                retire_in_flight(drive.in_flight, &fetch.entry.url);
                self.process_fetch_result(*fetch, state, context).await
            }
            Ok(Ok(FetchOutcome::Skipped(entry))) => {
                retire_in_flight(drive.in_flight, &entry.url);
                state.urls_filtered += 1;
                Ok(false)
            }
            Ok(Err((entry, error))) => {
                retire_in_flight(drive.in_flight, &entry.url);
                state.record_failed_fetch(&error);
                self.report_fetch_error(&entry.url, &error, context).await;
                Ok(false)
            }
            Err(_join_error) => {
                state.pages_failed += 1;
                Ok(false)
            }
        }
    }

    /// Emit the error events for a page that failed: its fetch, or the conversion of its body.
    pub(super) async fn report_fetch_error(&self, url: &str, error: &CrawlError, context: &LoopContext<'_>) {
        self.event_emitter
            .on_error(&ErrorEvent {
                url: url.to_owned(),
                error: error.to_string(),
            })
            .await;
        let _ = self.store.store_error(url, error).await;
        let error_event = CrawlEvent::Error {
            url: url.to_owned(),
            error: error.to_string(),
        };
        if let Some(sender) = context.tx {
            let _ = sender.send(error_event.clone()).await;
        }
        if let Some(ref sink) = self.event_sink {
            sink.emit(error_event).await;
        }
    }

    /// Check whether a URL should be fetched based on path filters and robots.txt.
    fn should_fetch_url(&self, entry: &FrontierEntry, context: &LoopContext<'_>, urls_filtered: &mut usize) -> bool {
        let exclude_regexes: &[PathPattern] = &context.exclude_regexes;
        let include_regexes: &[PathPattern] = &context.include_regexes;
        let robots = context.robots;
        let page_parsed = match Url::parse(&entry.url) {
            Ok(u) => u,
            Err(_) => return false,
        };
        let path = page_parsed.path();

        // ~keep `include_paths` and `exclude_paths` are both exempt at depth 0 (the seed): the
        // ~keep seed was not discovered through any filter, so a pattern meant for its children
        // ~keep must neither refuse a seed outside the include set nor silently drop one inside
        // ~keep the exclude set (crawlberg#773).
        if entry.depth > 0
            && !crate::helpers::passes_path_patterns(
                &page_parsed,
                exclude_regexes,
                include_regexes,
                true,
                crate::helpers::PathPatternTarget::from_config(&self.config),
                urls_filtered,
            )
        {
            return false;
        }
        if !matches!(robots, RobotsOutcome::AllowAll) {
            let host = page_parsed.host_str().unwrap_or("");
            let allowed = robots.allows(path);

            let _span = tracing::info_span!(
                "crawl.robots.check",
                { URL_DOMAIN } = host,
                { CRAWL_HOST } = host,
                { CRAWL_ALLOWED } = allowed,
            )
            .entered();

            if !allowed {
                registry()
                    .robots_blocked_total
                    .add(1, &[KeyValue::new("host", host.to_owned())]);
                *urls_filtered += 1;
                return false;
            }
        }

        true
    }
}

struct CrawlHop {
    entry: FrontierEntry,
    cursor: RedirectCursor,
    policy: RedirectPolicyState,
}

type HopError = Box<(FrontierEntry, CrawlError)>;
type HopOutput = Result<CrawlHopResult, HopError>;

enum HopWork {
    Ready(Box<CrawlHop>),
    Waiting {
        entry: FrontierEntry,
        waiting: Waiting<HopOutput>,
    },
}

enum CrawlHopResult {
    Waiting(HopWork),
    Ready(CrawlHop),
    Continue(CrawlHop),
    Complete(FetchOutcome),
}

/// The work in flight for one `drive_crawl_loop` run: what is queued, what is running,
/// and the latches that decide whether the frontier is worth asking again.
struct LoopDrive<'a> {
    /// Entries taken from the frontier but not yet spawned.
    ///
    /// ~keep Borrowed rather than owned: `run_crawl_loop` must be able to return both this
    /// ~keep and `in_flight` to the frontier on every exit path, error paths included.
    window: &'a mut Vec<FrontierEntry>,
    /// Entries whose fetch task is running, kept so an early exit can return them.
    in_flight: &'a mut Vec<FrontierEntry>,
    /// The running fetches. Dropping it, as every exit from the loop does, aborts them.
    join_set: JoinSet<HopOutput>,
    host_turns: HostTurns<HopWork>,
    prepare_backlog: std::collections::VecDeque<CrawlHop>,
    semaphore: Arc<Semaphore>,
    max_concurrent: usize,
    /// Whether the frontier may still hold work; cleared when a refill comes up short.
    frontier_may_have_entries: bool,
    host_selection_supported: bool,
    /// Whether `Frontier::is_empty` has already confirmed the drain since the last fetch.
    drain_confirmed: bool,
}

impl<'a> LoopDrive<'a> {
    fn new(
        window: &'a mut Vec<FrontierEntry>,
        in_flight: &'a mut Vec<FrontierEntry>,
        max_concurrent: usize,
        limiter: Arc<dyn RateLimiter>,
        context: Option<Arc<super::cooperative::CooperativeContext>>,
    ) -> Self {
        Self {
            window,
            in_flight,
            join_set: JoinSet::new(),
            host_turns: HostTurns::with_context(limiter, context),
            prepare_backlog: Default::default(),
            semaphore: Arc::new(Semaphore::new(max_concurrent)),
            max_concurrent,
            frontier_may_have_entries: true,
            host_selection_supported: true,
            drain_confirmed: false,
        }
    }
}

// ~keep An unsupported frontier cannot skip a blocked prefix in storage. Keep those
// entries in its bounded window instead of draining the backend into parked cursors.
fn take_unblocked(
    strategy: &dyn CrawlStrategy,
    window: &mut Vec<FrontierEntry>,
    blocked: &[String],
) -> Option<(usize, FrontierEntry)> {
    let indices = window
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| (!blocked.contains(&url_host(&entry.url))).then_some(index))
        .collect::<Vec<_>>();
    let eligible = indices.iter().map(|index| window[*index].clone()).collect::<Vec<_>>();
    let index = *indices.get(strategy.select_next(&eligible)?)?;
    Some((index, window.remove(index)))
}

/// Snapshot the statistics a [`CrawlStrategy`] is asked to judge the crawl by.
fn crawl_stats(state: &CrawlState, start_time: Instant) -> CrawlStats {
    CrawlStats {
        pages_crawled: state.pages_processed(),
        pages_failed: state.pages_failed,
        urls_discovered: state.urls_discovered,
        urls_filtered: state.urls_filtered,
        elapsed: start_time.elapsed(),
    }
}

/// ~keep EnteredSpan is !Send, so dequeue spans must be entered and dropped before any `.await`.
fn emit_dequeue_span(entry: &FrontierEntry, window_len: usize, state: &CrawlState) {
    let _iter_span = tracing::info_span!(
        "crawl.loop.iteration",
        { CRAWL_DEPTH } = entry.depth as i64,
        { CRAWL_FRONTIER_SIZE } = (window_len + state.frontier_pending) as i64,
        { CRAWL_PAGES_COMPLETED } = state.pages_processed() as i64,
    )
    .entered();
}

/// Claim the seed's already-fetched response when `url` is the seed.
///
/// ~keep The seed was already fetched to resolve its redirect chain. Reusing that response
/// ~keep is what stops the crawl from issuing a second identical request for it; every other
/// ~keep URL still fetches normally.
fn take_preloaded_response(preloaded: &mut Option<RedirectOutcome>, url: &str) -> Option<RedirectOutcome> {
    preloaded.take_if(|outcome| outcome.final_url == url)
}

async fn perform_hop(
    engine: CrawlEngine,
    hop: CrawlHop,
    exclude: Arc<[PathPattern]>,
    include: Arc<[PathPattern]>,
) -> HopOutput {
    let client = build_client(&engine.config).map_err(|error| Box::new((hop.entry.clone(), error)))?;
    let mut policy = RedirectPolicy::from_state(&engine, &client, &exclude, &include, hop.policy);
    match hop
        .cursor
        .step(&engine, Some(&mut policy), None, engine.crawl_hop())
        .await
        .map_err(|error| Box::new((hop.entry.clone(), error)))?
    {
        RedirectStep::Continue(cursor) => Ok(CrawlHopResult::Continue(CrawlHop {
            entry: hop.entry,
            cursor,
            policy: policy.into_state(),
        })),
        RedirectStep::Done(RedirectResolution::Fetched(outcome)) => {
            let redirect_count = outcome.redirect_count;
            extract_outcome(engine, hop.entry, *outcome, redirect_count)
                .await
                .map(CrawlHopResult::Complete)
        }
        RedirectStep::Done(RedirectResolution::Refused { .. }) => {
            Ok(CrawlHopResult::Complete(FetchOutcome::Skipped(hop.entry)))
        }
    }
}

/// The error a redirect chain ending on `status` is a failed fetch with, if any.
///
/// ~keep Shared by the seed and linked pages. A 404 at the end of a chain reaches the crawl as a
/// ~keep synthetic response, so the status has to be checked here. Only a status the direct fetch
/// ~keep also refuses (`status_error`) counts: a 451 or 501 is a page either way. Under
/// ~keep `soft_http_errors` the error page itself is wanted.
fn redirected_status_error(config: &CrawlConfig, status: u16, url: &str) -> Option<CrawlError> {
    if config.soft_http_errors {
        return None;
    }
    crate::http::status_error(status, url)
}

async fn extract_outcome(
    engine: CrawlEngine,
    entry: FrontierEntry,
    outcome: RedirectOutcome,
    redirect_count: usize,
) -> Result<FetchOutcome, HopError> {
    let RedirectOutcome {
        final_url,
        final_response: resp,
        browser_used,
        page_scan,
        ..
    } = outcome;
    if redirect_count > 0
        && let Some(error) = redirected_status_error(&engine.config, resp.status, &final_url)
    {
        return Err(Box::new((entry, error)));
    }
    let body_text = resp.body_text().clone();
    let (ssrf_refused_urls, browser_result_cookies, partial) = resp.landed.map_or_else(Default::default, |landed| {
        (landed.refused, landed.result_cookies, landed.partial)
    });
    let status_code = resp.status;
    let content_type = resp.content_type;
    let headers = resp.headers;
    let fetched = FetchedBody {
        body: resp.body,
        body_bytes: resp.body_bytes,
        body_text,
    };
    // ~keep The agent this page's request actually sent (rotation-aware); falls back to the
    // ~keep configured default when unset, exactly matching the previous behaviour when no
    // ~keep rotation is in play (crawlberg#423).
    let sent_user_agent = resp.sent_user_agent;

    // ~keep The base URL for extraction is where the content actually came from. Using the
    // ~keep original `entry.url` here would resolve every relative link/asset on a redirected
    // ~keep page against the wrong origin.
    let url_for_extract = final_url.clone();
    let content_type_clone = content_type.clone();
    let parsed_final_url = Url::parse(&final_url)
        .map_err(|error| Box::new((entry.clone(), CrawlError::other(format!("invalid final URL: {error}")))))?;
    let robots_user_agent = sent_user_agent
        .unwrap_or_else(|| crate::helpers::default_robots_user_agent(&engine.config, &parsed_final_url).to_owned());
    let header_robots =
        crate::scrape::RobotsDirectives::from_header_values(headers.get("x-robots-tag"), &robots_user_agent);

    let mut page_ext = tokio::task::spawn_blocking(move || {
        blocking_extract_page(
            &url_for_extract,
            &content_type_clone,
            header_robots,
            &robots_user_agent,
            fetched,
            page_scan,
        )
    })
    .await
    .map_err(|e| Box::new((entry.clone(), CrawlError::other(format!("extraction task failed: {e}")))))?;

    if !page_ext.is_binary && !page_ext.is_pdf {
        let document_url = parsed_final_url;
        crate::html::append_refresh_header_link(&mut page_ext.extraction.links, &headers, &document_url);
    }
    Ok(FetchOutcome::Fetched(Box::new(FetchResult {
        entry,
        status_code,
        content_type,
        body: page_ext.body,
        body_bytes: page_ext.body_bytes,
        headers,
        extraction: page_ext.extraction,
        robots: page_ext.robots,
        is_binary: page_ext.is_binary,
        is_pdf: page_ext.is_pdf,
        detected_charset: page_ext.detected_charset,
        page_scan: Some(page_ext.page_scan),
        final_url,
        redirect_count,
        browser_used,
        ssrf_refused_urls,
        browser_result_cookies,
        partial,
    })))
}

#[cfg(test)]
#[path = "crawl_scheduling_tests.rs"]
mod crawl_scheduling_tests;
