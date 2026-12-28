use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::AssetCategory;
use super::dispatch::DispatchProfile;
use crate::error::CrawlError;
use crate::net::SsrfPolicy;

/// Upper bound accepted for `CrawlConfig::max_depth`.
const MAX_CRAWL_DEPTH: usize = 100;

/// Upper bound accepted for `CrawlConfig::max_redirects`.
const MAX_REDIRECT_HOPS: usize = 100;

/// Range a `CrawlConfig::retry_codes` entry must fall in to be a real HTTP status code.
const HTTP_STATUS_CODE_RANGE: std::ops::RangeInclusive<u16> = 100..=599;

/// Upper bound accepted for `CrawlConfig::retry_count`.
///
/// ~keep `retry_count` is caller-supplied through every language binding. `compute_backoff_ms`
/// ~keep caps each individual delay at `retry_max_delay_ms` (default 60_000ms), so no bounded
/// ~keep `retry_count` can produce a multi-day sleep through it whatever the exponent -- an
/// ~keep earlier version of this comment claimed attempt 30 was a 12.4-day sleep, which was
/// ~keep wrong by 100x and reachable only without the cap. The bound exists to reject
/// ~keep obviously-mistaken input: unbounded, one failing URL retries for as long as the caller
/// ~keep asked, at up to `retry_max_delay_ms` apart, stalling the crawl on it instead of failing
/// ~keep it and moving on.
const MAX_RETRY_COUNT: usize = 20;

/// Default for `CrawlConfig::retry_initial_delay_ms`.
const DEFAULT_RETRY_INITIAL_DELAY_MS: u64 = 100;

/// Default for `CrawlConfig::retry_max_delay_ms`.
const DEFAULT_RETRY_MAX_DELAY_MS: u64 = 60_000;

/// Default for `CrawlConfig::tracking_params`: the query-parameter name patterns
/// `strip_tracking_params` removes once it is enabled.
fn default_tracking_params() -> Vec<String> {
    vec![
        "utm_*".to_owned(),
        "fbclid".to_owned(),
        "gclid".to_owned(),
        "ref".to_owned(),
    ]
}
mod credentials;
mod debug;
mod primitives;
mod sections;
mod untrusted;

// ~keep These names are the binding-generator surface (`crates/crawlberg-{wasm,node,py,php,ffi}`)
// ~keep and are re-exported from `crate::types`; the submodule split must stay invisible to them.
pub use credentials::{AuthConfig, ProxyConfig};
pub use primitives::{
    BrowserBackend, BrowserMode, BrowserWait, ContentFilterKind, CrawlStrategyKind, DocumentContentEncoding,
    ExtractionMeta,
};
#[cfg(feature = "browser-chromiumoxide")]
pub(crate) use sections::chrome_switch_name;
#[cfg(test)]
pub(crate) use sections::executable_temp_file;
#[cfg(any(feature = "browser-chromiumoxide", feature = "browser-native"))]
pub(crate) use sections::warn_ignored_launch_options;
pub use sections::{BrowserConfig, ContentConfig};
pub(crate) use sections::{check_chrome_args, check_chrome_executable, endpoint_header_map};
pub use untrusted::{UNTRUSTED_CALLER_FORBIDDEN_FIELDS, reject_untrusted_fields};

pub(crate) use primitives::duration_ms;

/// Configuration for crawl, scrape, and map operations.
#[derive(Clone, Serialize, Deserialize)]
#[cfg_attr(
    alef,
    alef(legacy_constructor_fields = [
        "max_depth",
        "max_pages",
        "max_links_per_page",
        "max_concurrent",
        "crawl_strategy",
        "content_filter",
        "bm25_query",
        "bm25_threshold",
        "respect_robots_txt",
        "soft_http_errors",
        "user_agent",
        "stay_on_domain",
        "allow_subdomains",
        "include_paths",
        "exclude_paths",
        "path_patterns_match_query",
        "path_patterns_match_url",
        "dedup_include_query",
        "strip_tracking_params",
        "tracking_params",
        "custom_headers",
        "request_timeout",
        "rate_limit_ms",
        "max_redirects",
        "retry_count",
        "retry_codes",
        "retry_initial_delay_ms",
        "retry_max_delay_ms",
        "rate_limit_jitter_ratio",
        "cookies_enabled",
        "auth",
        "max_body_size",
        "remove_tags",
        "content",
        "map_limit",
        "map_search",
        "download_assets",
        "asset_types",
        "max_asset_size",
        "browser",
        "proxy",
        "user_agents",
        "capture_screenshot",
        "follow_document_urls",
        "document_url_depth",
        "download_documents",
        "document_max_size",
        "document_mime_types",
        "document_output_dir",
        "document_content_encoding",
        "warc_output",
        "browser_profile",
        "save_browser_profile",
        "ssrf",
        "ssrf_deny_private_explicit",
    ], constructor_history = [[
        "max_depth",
        "max_pages",
        "max_links_per_page",
        "max_concurrent",
        "crawl_strategy",
        "content_filter",
        "bm25_query",
        "bm25_threshold",
        "respect_robots_txt",
        "soft_http_errors",
        "user_agent",
        "stay_on_domain",
        "allow_subdomains",
        "include_paths",
        "exclude_paths",
        "path_patterns_match_query",
        "path_patterns_match_url",
        "dedup_include_query",
        "strip_tracking_params",
        "tracking_params",
        "custom_headers",
        "request_timeout",
        "rate_limit_ms",
        "max_redirects",
        "retry_count",
        "retry_codes",
        "retry_initial_delay_ms",
        "retry_max_delay_ms",
        "rate_limit_jitter_ratio",
        "cookies_enabled",
        "auth",
        "max_body_size",
        "remove_tags",
        "content",
        "map_limit",
        "map_search",
        "download_assets",
        "asset_types",
        "max_asset_size",
        "browser",
        "proxy",
        "user_agents",
        "capture_screenshot",
        "follow_document_urls",
        "document_url_depth",
        "download_documents",
        "document_max_size",
        "document_mime_types",
        "document_output_dir",
        "document_content_encoding",
        "warc_output",
        "browser_profile",
        "save_browser_profile",
        "ssrf",
        "ssrf_deny_private_explicit",
        "danger_accept_invalid_certs",
    ]])
)]
#[serde(deny_unknown_fields, default)]
pub struct CrawlConfig {
    /// Maximum crawl depth (number of link hops from the start URL).
    pub max_depth: Option<usize>,
    /// Maximum number of pages to crawl.
    pub max_pages: Option<usize>,
    /// Maximum links enqueued from a single page. Defaults to 10000.
    ///
    /// Bounds the work one hostile or pathological page can create; links past the
    /// cap are dropped and a warning is logged.
    pub max_links_per_page: Option<usize>,
    /// Maximum number of concurrent requests.
    pub max_concurrent: Option<usize>,
    /// Traversal order. Defaults to breadth-first.
    ///
    /// A frontier or strategy set explicitly on `CrawlEngineBuilder` takes precedence over
    /// this field.
    pub crawl_strategy: CrawlStrategyKind,
    /// Content filter applied to each page. `None` keeps every page.
    ///
    /// A content filter set explicitly on `CrawlEngineBuilder` takes precedence.
    pub content_filter: Option<ContentFilterKind>,
    /// Query the BM25 content filter scores pages against. Required by `ContentFilterKind::Bm25`.
    pub bm25_query: Option<String>,
    /// Minimum BM25 score a page must reach to be kept. Defaults to `0.0`.
    pub bm25_threshold: Option<f64>,
    /// Whether to respect robots.txt directives. A crawl that respects them also honours
    /// the page's own robots instructions: it does not follow the links of a page marked
    /// `nofollow` by its robots meta tag or an `X-Robots-Tag` header. A link marked
    /// `rel="nofollow"` is a hint, not a robots directive, and is still followed. A `noindex`
    /// page is still crawled and its links followed; the page result marks it with
    /// `noindex_detected`.
    pub respect_robots_txt: bool,
    /// When true, readable HTTP error responses (4xx and 5xx) are surfaced as
    /// `ScrapeResult` records with their status and body rather than raised as errors.
    /// WAF blocks report their original 4xx/5xx status, or 403 for a block served as 2xx.
    /// Default `false` raises errors for recognized error statuses in both `scrape`
    /// and `crawl`, including a 404 reached through redirects.
    #[serde(default)]
    pub soft_http_errors: bool,
    /// Custom user-agent string.
    pub user_agent: Option<String>,
    /// Whether to confine *document* links (`.pdf`, `.docx`, `.zip`, ...) to the seed domain.
    ///
    /// Page links are always confined to the seed host, widened to its subdomains by
    /// [`Self::allow_subdomains`]; this flag does not loosen that. It applies only to document
    /// links, which are classified by file extension before their host is considered and so
    /// are followed cross-host by default -- the usual case being documents served from a CDN
    /// or object store. Set this to `true` to require documents to live on the seed domain too.
    pub stay_on_domain: bool,
    /// Whether subdomains of the seed host are in scope.
    ///
    /// Applies to page links unconditionally, and to document links when
    /// [`Self::stay_on_domain`] is set.
    pub allow_subdomains: bool,
    /// Regex patterns for paths to include during crawling.
    #[serde(default)]
    pub include_paths: Vec<String>,
    /// Regex patterns for paths to exclude during crawling. The seed URL is never excluded.
    #[serde(default)]
    pub exclude_paths: Vec<String>,
    /// Whether `include_paths`/`exclude_paths` match against `path?query` instead of just
    /// `path`. Defaults to `false`, matching path only: a pattern anchored with `$` (e.g.
    /// `/feed/?$`) changes meaning once the query joins the matched text, so this must stay
    /// opt-in rather than silently changing what an existing config matches. Has no effect
    /// when [`Self::path_patterns_match_url`] is `true`.
    #[serde(default)]
    pub path_patterns_match_query: bool,
    /// Whether `include_paths`/`exclude_paths` match against the full URL,
    /// `scheme://host[:port]/path?query`, so a pattern can scope by host. Defaults to `false`.
    /// When `true` it takes precedence over [`Self::path_patterns_match_query`]: the query is
    /// part of the full URL whatever that flag says. The matched text never contains a
    /// `user:password@`, a fragment or a default port, and the host is in punycode
    /// (`bücher.de` is matched as `xn--bcher-kva.de`).
    #[serde(default)]
    pub path_patterns_match_url: bool,
    /// Whether the crawl-dedup key includes the query string, sorted by parameter name.
    /// Defaults to `true`: `/item?id=1` and `/item?id=2` are distinct pages, each fetched once.
    /// Set to `false` to merge query variants and fetch only the first. Session parameters
    /// produce a page for each distinct value unless removed with `strip_tracking_params`.
    pub dedup_include_query: bool,
    /// Whether to strip `tracking_params` from a discovered URL before it is deduplicated,
    /// fetched, and reported. Defaults to `false`, so no tracking parameters are stripped
    /// unless explicitly enabled.
    #[serde(default)]
    pub strip_tracking_params: bool,
    /// Query parameter name patterns to strip when `strip_tracking_params` is `true`. A
    /// pattern ending in `*` matches by prefix (`utm_*` matches `utm_source`, `utm_campaign`,
    /// ...); any other pattern matches the parameter name exactly. Defaults to
    /// `["utm_*", "fbclid", "gclid", "ref"]`, applied only once `strip_tracking_params` is
    /// enabled.
    #[serde(default = "default_tracking_params")]
    pub tracking_params: Vec<String>,
    /// Custom HTTP headers sent only to the seed URL's host by default, on any scheme or port.
    /// Explicitly authorize individual headers for admitted subdomains with
    /// [`Self::subdomain_header_allowlist`]. Other hosts never receive these headers.
    #[serde(default)]
    #[cfg_attr(alef, alef(sensitive))]
    pub custom_headers: HashMap<String, String>,
    /// Timeout for individual HTTP requests (in milliseconds when serialized).
    #[serde(with = "duration_ms")]
    pub request_timeout: Duration,
    /// Per-domain rate limit in milliseconds. When set, enforces a minimum delay
    /// between requests to the same domain, in HTTP mode and before each page load in
    /// browser mode. When `None`, HTTP mode uses 200ms and browser mode applies no delay.
    pub rate_limit_ms: Option<u64>,
    /// Maximum number of redirects to follow.
    pub max_redirects: usize,
    /// Number of retry attempts for failed requests. Bounded by [`MAX_RETRY_COUNT`].
    pub retry_count: usize,
    /// HTTP status codes that should trigger a retry. When empty, every rate limit, server
    /// error, bad gateway and timeout is retried. When set, only a failure whose status is
    /// listed is retried, so a timeout without a response is not.
    #[serde(default)]
    pub retry_codes: Vec<u16>,
    /// Initial delay, in milliseconds, before the first retry. Doubled on each
    /// subsequent attempt (capped at `retry_max_delay_ms`). Defaults to 100ms.
    pub retry_initial_delay_ms: u64,
    /// Upper bound, in milliseconds, on the exponential retry backoff. A 429 or 503 whose
    /// `Retry-After` is longer than the backoff is waited out, but one that exceeds this bound
    /// ends the retries with a warning instead (so `0` abandons the retry on any positive
    /// `Retry-After`). Defaults to 60s.
    pub retry_max_delay_ms: u64,
    /// Fraction of the per-domain rate-limit delay to randomly jitter by, in `[0.0, 1.0]`.
    /// `0.0` (the default) applies no jitter and preserves the previous fixed-interval
    /// behaviour; `0.1` jitters the delay by up to ±10%.
    pub rate_limit_jitter_ratio: f64,
    /// Whether to enable cookie handling.
    pub cookies_enabled: bool,
    /// Authentication configuration.
    pub auth: Option<AuthConfig>,
    /// Maximum response body size in bytes.
    ///
    /// `None` does not mean unbounded: an unset cap falls back to a 100 MiB safety
    /// ceiling, because HTTP responses are decompressed while being read and a few
    /// hundred compressed bytes can otherwise expand to gigabytes in memory. To read
    /// bodies larger than that, set this explicitly.
    pub max_body_size: Option<usize>,
    /// CSS selectors for tags to remove from HTML before processing.
    #[serde(default)]
    pub remove_tags: Vec<String>,
    /// Content extraction and conversion configuration.
    #[serde(default)]
    pub content: ContentConfig,
    /// Maximum number of URLs to return from a map operation.
    pub map_limit: Option<usize>,
    /// Search filter for map results (case-insensitive substring match on URLs).
    pub map_search: Option<String>,
    /// Whether to download assets (CSS, JS, images, etc.) from the page.
    pub download_assets: bool,
    /// Filter for asset categories to download.
    #[serde(default)]
    pub asset_types: Vec<AssetCategory>,
    /// Maximum size in bytes for individual asset downloads.
    pub max_asset_size: Option<usize>,
    /// Browser configuration.
    #[serde(default)]
    pub browser: BrowserConfig,
    /// Proxy configuration for HTTP requests.
    pub proxy: Option<ProxyConfig>,
    /// List of user-agent strings for rotation. If non-empty, overrides `user_agent`.
    #[serde(default)]
    pub user_agents: Vec<String>,
    /// Whether to capture a screenshot when using the browser.
    ///
    /// Only supported by `scrape()` with `BrowserBackend::Chromiumoxide` and
    /// `BrowserMode::Always` or `Stealth`. A screenshot is 100–500 KB of PNG per page,
    /// so `crawl()` does not carry screenshots in `CrawlPageResult`/`CrawlResult` at
    /// all — a multi-thousand-page crawl holding one per page in memory is not a safe
    /// default. Setting this with any other configuration (a different backend,
    /// `BrowserMode::Auto`/`Never`, or during `crawl()`) has no effect and logs a
    /// warning rather than silently doing nothing.
    pub capture_screenshot: bool,
    /// Re-enqueue discovered `LinkType::Document` URLs into the crawl frontier so
    /// the crawl follows links *from* document pages (PDFs, etc.) as it would
    /// from HTML pages. Default: `false` (documents terminate at materialisation).
    #[serde(default)]
    pub follow_document_urls: bool,
    /// Maximum document-depth (from the seed URL through document links only)
    /// when `follow_document_urls` is true. `None` means inherit `max_depth`.
    /// Independent of `max_depth`: a document URL is enqueued only if BOTH the
    /// outer `max_depth` and (if set) `document_url_depth` permit it.
    #[serde(default)]
    pub document_url_depth: Option<u32>,
    /// Whether to download non-HTML documents (PDF, DOCX, images, code, etc.) instead of skipping them.
    /// Defaults to `true` — unlike `download_assets` and `capture_screenshot`, which default to `false`.
    pub download_documents: bool,
    /// Maximum size in bytes for document downloads. Defaults to 50 MB.
    pub document_max_size: Option<usize>,
    /// Allowlist of MIME types to download. If empty, uses built-in defaults.
    #[serde(default)]
    pub document_mime_types: Vec<String>,
    /// Directory to stream downloaded document bytes into instead of holding them in
    /// memory on `DownloadedDocument.content`. When set, `content` is left empty and
    /// `DownloadedDocument.content_path` is populated with `<dir>/<content_hash>.<ext>`.
    /// `None` (default) preserves today's in-memory-only behavior. Has no effect on
    /// wasm32, which has no filesystem — use `document_content_encoding` there instead.
    #[serde(default)]
    pub document_output_dir: Option<PathBuf>,
    /// Opt-in encoding that duplicates `DownloadedDocument.content` into a serializable
    /// field for language bindings that need the bytes in-memory (`content` itself is
    /// `alef(skip)`ed). `None` (default) means no encoding is produced. Independent of
    /// `document_output_dir` — set both to get a file on disk and an in-memory copy.
    #[serde(default)]
    pub document_content_encoding: Option<DocumentContentEncoding>,
    /// Path to write WARC output. If `None`, WARC output is disabled.
    pub warc_output: Option<PathBuf>,
    /// Named browser profile for persistent sessions (cookies, localStorage).
    ///
    /// Chromiumoxide backend only. The native backend runs an in-process JavaScript
    /// engine with no Chrome process and therefore no profile directory, so this is
    /// ignored there and logs a warning. It is also ignored — with a warning — when a
    /// shared browser pool is in use (the pool launches before any per-crawl config
    /// exists) or when connecting to an external CDP endpoint whose process crawlberg
    /// does not own.
    pub browser_profile: Option<String>,
    /// Whether to save changes back to the browser profile on exit.
    pub save_browser_profile: bool,
    /// SSRF policy for outbound network requests. Default: deny private networks,
    /// allow http/https only, max 5 redirects.
    ///
    /// All policy fields are exposed to language bindings.
    ///
    /// **wasm32 (including Node.js): `deny_private` does not stop hostname-based
    /// requests.** There is no DNS resolution on this target, so only a literal IP host is
    /// checked against the policy — a domain name is always permitted, regardless of
    /// `deny_private`. Under Node, where `fetch` enforces no CORS, this means a service
    /// embedding the wasm binding can be driven to internal hosts by domain name even with
    /// `deny_private = true`. Enforce egress restrictions at the network layer for that
    /// deployment target; do not rely on this field. See `crawlberg::net::validate_url`.
    #[serde(default = "SsrfPolicy::from_env")]
    pub ssrf: SsrfPolicy,
    /// Pins [`SsrfPolicy::deny_private`] to a caller-chosen value, bypassing the
    /// `CRAWLBERG_ALLOW_PRIVATE_NETWORK` operator override entirely for this config.
    ///
    /// `ssrf.deny_private` is a plain, always-serialized `bool`: several alef-generated
    /// bindings construct `SsrfPolicy::default()` (hardcoding `deny_private: true`)
    /// whenever their caller never touches SSRF settings at all, so `true` on that field
    /// alone cannot distinguish "the caller wants private networks denied" from "the
    /// binding's own structural default landed on `true`". The environment variable
    /// exists precisely to resolve that ambiguity in the common case by treating any
    /// `true` as inconclusive and deferring to the operator.
    ///
    /// Set this field when that default-deferral is wrong for your call — e.g. a test
    /// that must prove `deny_private: true` still denies even while the operator has set
    /// `CRAWLBERG_ALLOW_PRIVATE_NETWORK` suite-wide for every other call. `None` (default)
    /// preserves today's behavior: the environment variable may still flip
    /// `ssrf.deny_private` to `false`. `Some(value)` pins `ssrf.deny_private` to `value`
    /// and the environment variable is not consulted for this config.
    #[serde(default)]
    pub ssrf_deny_private_explicit: Option<bool>,
    /// Pluggable dispatch components: bypass provider, escalation strategy,
    /// retry policy, WAF classifier, domain state, escalation budget, and
    /// max_total_attempts.
    ///
    /// When `None`, the engine uses its built-in defaults (no bypass, `BrowserOnly`
    /// strategy, `SimpleRetryPolicy`, built-in WAF classifier, no domain state,
    /// unlimited budget, 10 total attempt cap).
    ///
    /// Rust-only advanced field. Generated language bindings do not expose
    /// pluggable dispatch components; language clients use the built-in
    /// dispatch defaults configured by the Rust engine.
    ///
    /// Not serializable — Rust callers construct this at runtime and skip it
    /// in TOML/JSON configs.
    #[serde(skip)]
    #[cfg_attr(alef, alef(skip))]
    pub dispatch: Option<DispatchProfile>,
    /// The seed host that credentials are scoped to, and the credentials the seed URL carried.
    ///
    /// Set by the engine when it admits a seed URL; a caller cannot build one and leaves it
    /// `None`.
    #[doc(hidden)]
    #[serde(skip)]
    #[cfg_attr(alef, alef(skip))]
    pub credential_scope: Option<crate::net::CredentialScope>,
    /// The cookie store of the engine that holds this configuration.
    ///
    /// Set by the engine when it is built: a new store when `cookies_enabled` is on, `None` when
    /// it is off. A caller leaves it `None`.
    #[doc(hidden)]
    #[cfg(not(target_arch = "wasm32"))]
    #[serde(skip)]
    #[cfg_attr(alef, alef(skip))]
    pub cookie_store: Option<std::sync::Arc<crate::net::cookie::PolicyCookieStore>>,
    /// Shared browser pool for reusing Chrome across requests (not serializable).
    /// A session pool is optional: without one, requests reuse Chrome with fresh Pages.
    #[cfg(feature = "browser-chromiumoxide")]
    #[serde(skip)]
    #[cfg_attr(alef, alef(skip))]
    pub browser_pool: Option<std::sync::Arc<crate::browser_pool::BrowserPool>>,
    /// Optional [`crate::ProxyProvider`] for per-request proxy rotation. Takes
    /// precedence over the static [`ProxyConfig`] in `proxy` when set. A native
    /// browser render goes through the proxy it picks for the page, unless
    /// `browser.proxy` is set. The Chrome backend refuses to render with a
    /// provider unless `browser.proxy` is set. Not serializable — Rust callers
    /// inject at runtime.
    #[serde(skip)]
    pub proxy_provider: Option<std::sync::Arc<dyn crate::ProxyProvider>>,
    /// Shared browser session pool for session affinity (not serializable).
    /// When set alongside `session_affinity: true` in BrowserConfig, the pool
    /// is used to cache Pages by (domain, proxy) so cookies and fingerprint
    /// persist across requests.
    #[cfg(feature = "browser-chromiumoxide")]
    #[serde(skip)]
    #[cfg_attr(alef, alef(skip))]
    pub browser_session_pool: Option<std::sync::Arc<crate::browser_session_pool::BrowserSessionPool>>,
    /// Accept invalid TLS certificates for page and robots.txt requests.
    /// Defaults to false. Enable only for sites whose certificates you explicitly trust.
    /// The browser backends also apply this setting before navigation.
    /// On WebAssembly, enabling this setting returns `Unsupported`: the host's Fetch
    /// implementation controls certificate validation.
    #[serde(default)]
    pub danger_accept_invalid_certs: bool,
    /// Custom header names explicitly authorized for proper subdomains when
    /// [`Self::allow_subdomains`] is true. Empty by default; names match case-insensitively.
    /// Authorization, cookies, other standard credential headers, and the header named by
    /// [`Self::auth`] remain seed-host-only even when listed. HTTP, Chromiumoxide, and the
    /// native browser backend apply this policy to each request and redirect hop.
    #[serde(default)]
    pub subdomain_header_allowlist: Vec<String>,
}

impl Default for CrawlConfig {
    fn default() -> Self {
        Self {
            max_depth: None,
            max_pages: None,
            max_links_per_page: None,
            max_concurrent: None,
            crawl_strategy: CrawlStrategyKind::Bfs,
            content_filter: None,
            bm25_query: None,
            bm25_threshold: None,
            respect_robots_txt: false,
            soft_http_errors: false,
            danger_accept_invalid_certs: false,
            user_agent: None,
            stay_on_domain: false,
            allow_subdomains: false,
            include_paths: Vec::new(),
            exclude_paths: Vec::new(),
            path_patterns_match_query: false,
            path_patterns_match_url: false,
            dedup_include_query: true,
            strip_tracking_params: false,
            tracking_params: default_tracking_params(),
            custom_headers: HashMap::new(),
            subdomain_header_allowlist: Vec::new(),
            request_timeout: Duration::from_secs(30),
            rate_limit_ms: None,
            max_redirects: 10,
            retry_count: 0,
            retry_codes: Vec::new(),
            retry_initial_delay_ms: DEFAULT_RETRY_INITIAL_DELAY_MS,
            retry_max_delay_ms: DEFAULT_RETRY_MAX_DELAY_MS,
            rate_limit_jitter_ratio: 0.0,
            cookies_enabled: false,
            auth: None,
            max_body_size: None,
            remove_tags: Vec::new(),
            content: ContentConfig::default(),
            map_limit: None,
            map_search: None,
            download_assets: false,
            asset_types: Vec::new(),
            max_asset_size: None,
            browser: BrowserConfig::default(),
            proxy: None,
            user_agents: Vec::new(),
            capture_screenshot: false,
            follow_document_urls: false,
            document_url_depth: None,
            download_documents: true,
            document_max_size: Some(50 * 1024 * 1024),
            document_mime_types: Vec::new(),
            document_output_dir: None,
            document_content_encoding: None,
            warc_output: None,
            browser_profile: None,
            save_browser_profile: false,
            ssrf: SsrfPolicy::from_env(),
            ssrf_deny_private_explicit: None,
            dispatch: None,
            credential_scope: None,
            #[cfg(not(target_arch = "wasm32"))]
            cookie_store: None,
            #[cfg(feature = "browser-chromiumoxide")]
            browser_pool: None,
            #[cfg(feature = "browser-chromiumoxide")]
            browser_session_pool: None,
            proxy_provider: None,
        }
    }
}

impl CrawlConfig {
    /// Start a fluent builder for `CrawlConfig`. See [`crate::CrawlConfigBuilder`].
    #[cfg_attr(alef, alef(skip))]
    pub fn builder() -> crate::types::builder::CrawlConfigBuilder {
        crate::types::builder::CrawlConfigBuilder::default()
    }

    /// Validate the configuration, returning an error if any values are invalid.
    ///
    /// Only the first violation encountered is reported, not every one, so fixing a rejected
    /// configuration can surface a further error on the next attempt.
    // ~keep Everything above is copied verbatim into all sixteen generated language bindings, so
    // ~keep it says what a caller in any language observes and nothing about Rust. The
    // ~keep maintenance facts live here instead: the sequence of checks below IS that observable
    // ~keep order, and `validate_reports_violations_in_a_fixed_order` walks all 20 violations to
    // ~keep pin it, so reordering these calls will fail that test rather than slip through.
    pub fn validate(&self) -> Result<(), crate::error::CrawlError> {
        self.validate_max_concurrent()?;
        self.validate_content_filter()?;
        self.validate_browser_wait()?;
        self.validate_traversal_limits()?;
        self.ssrf
            .validate_scheme_allowlist()
            .map_err(CrawlError::invalid_config)?;
        self.ssrf.validate_denylist().map_err(CrawlError::invalid_config)?;
        self.validate_max_body_size()?;
        self.validate_proxy()?;
        self.validate_auth()?;
        self.validate_path_patterns()?;
        self.validate_retry_codes()?;
        self.validate_retry_count()?;
        self.validate_request_timeout()?;
        self.validate_browser_endpoint()?;
        self.validate_browser_launch()?;
        self.validate_content_formatting()?;
        self.validate_subdomain_header_allowlist()?;
        #[cfg(target_arch = "wasm32")]
        self.validate_wasm_transport()?;
        Ok(())
    }

    #[cfg(any(target_arch = "wasm32", test))]
    fn validate_wasm_transport(&self) -> Result<(), CrawlError> {
        if self.danger_accept_invalid_certs {
            return Err(CrawlError::unsupported(
                "danger_accept_invalid_certs is unavailable on WebAssembly; host Fetch controls TLS verification",
            ));
        }
        Ok(())
    }

    fn validate_content_formatting(&self) -> Result<(), CrawlError> {
        if self.content.bullets.is_empty() || !self.content.bullets.chars().all(|c| matches!(c, '-' | '*' | '+')) {
            return Err(CrawlError::invalid_config(
                "content.bullets must contain only Markdown list markers (-, *, +)",
            ));
        }
        const MAX_LIST_INDENT_WIDTH: usize = 256;
        if !(1..=MAX_LIST_INDENT_WIDTH).contains(&self.content.list_indent_width) {
            return Err(CrawlError::invalid_config(
                "content.list_indent_width must be between 1 and 256",
            ));
        }
        if !matches!(self.content.strong_em_symbol.as_str(), "*" | "_") {
            return Err(CrawlError::invalid_config("content.strong_em_symbol must be * or _"));
        }
        Ok(())
    }

    fn validate_max_concurrent(&self) -> Result<(), CrawlError> {
        if let Some(0) = self.max_concurrent {
            return Err(CrawlError::invalid_config("max_concurrent must be > 0"));
        }
        Ok(())
    }

    fn validate_content_filter(&self) -> Result<(), CrawlError> {
        // ~keep Reject rather than fall back to keeping every page: a filter that silently
        // does nothing looks identical to one that matched everything.
        if self.content_filter == Some(ContentFilterKind::Bm25) && self.bm25_query.is_none() {
            return Err(CrawlError::invalid_config(
                "bm25_query is required when content_filter is bm25",
            ));
        }
        Ok(())
    }

    fn validate_browser_wait(&self) -> Result<(), CrawlError> {
        if self.browser.wait == BrowserWait::Selector && self.browser.wait_selector.is_none() {
            return Err(CrawlError::invalid_config(
                "browser.wait_selector required when browser.wait is Selector",
            ));
        }
        Ok(())
    }

    fn validate_traversal_limits(&self) -> Result<(), CrawlError> {
        if let Some(max_depth) = self.max_depth
            && max_depth > MAX_CRAWL_DEPTH
        {
            return Err(CrawlError::invalid_config(format!(
                "max_depth must be <= {MAX_CRAWL_DEPTH} (got {max_depth})"
            )));
        }
        if let Some(max_pages) = self.max_pages
            && max_pages == 0
        {
            return Err(CrawlError::invalid_config("max_pages must be > 0"));
        }
        if self.max_redirects > MAX_REDIRECT_HOPS {
            return Err(CrawlError::invalid_config(format!(
                "max_redirects must be <= {MAX_REDIRECT_HOPS}"
            )));
        }
        Ok(())
    }

    fn validate_max_body_size(&self) -> Result<(), CrawlError> {
        if let Some(max_body_size) = self.max_body_size
            && max_body_size == 0
        {
            return Err(CrawlError::invalid_config("max_body_size must be > 0"));
        }
        Ok(())
    }

    fn validate_proxy(&self) -> Result<(), CrawlError> {
        use crate::proxy::{admit_proxy, chrome_proxy, ensure_supported_scheme};
        if let Some(proxy) = &self.proxy {
            let admitted = admit_proxy(proxy)?;
            ensure_supported_scheme(admitted.address())?;
            if self.chrome_renders_through_the_crawl_proxy() && admitted.credentials().is_some() {
                return Err(CrawlError::invalid_config(
                    "the Chrome backend cannot use a proxy with a username or password, and a Chrome \
                     render uses proxy when browser.proxy is not set; set browser.proxy to a proxy \
                     that needs no credentials, use the native backend, or set browser.mode to never",
                ));
            }
        }
        if let Some(proxy) = &self.browser.proxy {
            match self.browser.backend {
                BrowserBackend::Native => ensure_supported_scheme(admit_proxy(proxy)?.address())?,
                BrowserBackend::Chromiumoxide => {
                    chrome_proxy(proxy)?;
                }
            }
        }
        Ok(())
    }

    /// Whether a Chrome render can take the crawl-wide `proxy`: this build has Chrome, the
    /// backend is Chrome, `browser.proxy` is not set and the mode allows a render.
    fn chrome_renders_through_the_crawl_proxy(&self) -> bool {
        cfg!(feature = "browser-chromiumoxide")
            && self.browser.backend == BrowserBackend::Chromiumoxide
            && self.browser.proxy.is_none()
            && self.browser.mode != BrowserMode::Never
    }

    fn validate_auth(&self) -> Result<(), CrawlError> {
        let Some(ref auth) = self.auth else {
            return Ok(());
        };
        match auth {
            AuthConfig::Basic { username, .. } if username.is_empty() => {
                Err(CrawlError::invalid_config("auth.basic.username must not be empty"))
            }
            AuthConfig::Bearer { token } if token.is_empty() => {
                Err(CrawlError::invalid_config("auth.bearer.token must not be empty"))
            }
            AuthConfig::Header { name, value } if name.is_empty() || value.is_empty() => Err(
                CrawlError::invalid_config("auth.header.name and auth.header.value must not be empty"),
            ),
            _ => Ok(()),
        }
    }

    fn validate_subdomain_header_allowlist(&self) -> Result<(), CrawlError> {
        for name in &self.subdomain_header_allowlist {
            if name == "*" || reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err() {
                return Err(CrawlError::invalid_config(
                    "subdomain_header_allowlist entries must be valid HTTP header names, without wildcards",
                ));
            }
        }
        Ok(())
    }

    fn validate_path_patterns(&self) -> Result<(), CrawlError> {
        for pattern in &self.include_paths {
            crate::helpers::PathPattern::new(pattern)
                .map_err(|e| CrawlError::invalid_config(format!("invalid include_path regex '{pattern}': {e}")))?;
        }
        for pattern in &self.exclude_paths {
            crate::helpers::PathPattern::new(pattern)
                .map_err(|e| CrawlError::invalid_config(format!("invalid exclude_path regex '{pattern}': {e}")))?;
        }
        Ok(())
    }

    fn validate_retry_codes(&self) -> Result<(), CrawlError> {
        for &code in &self.retry_codes {
            if !HTTP_STATUS_CODE_RANGE.contains(&code) {
                return Err(CrawlError::invalid_config(format!("invalid retry code: {code}")));
            }
        }
        Ok(())
    }

    fn validate_retry_count(&self) -> Result<(), CrawlError> {
        if self.retry_count > MAX_RETRY_COUNT {
            return Err(CrawlError::invalid_config(format!(
                "retry_count must be <= {MAX_RETRY_COUNT} (got {})",
                self.retry_count
            )));
        }
        Ok(())
    }

    fn validate_request_timeout(&self) -> Result<(), CrawlError> {
        if self.request_timeout.is_zero() {
            return Err(CrawlError::invalid_config("request_timeout must be > 0"));
        }
        Ok(())
    }

    fn validate_browser_endpoint(&self) -> Result<(), CrawlError> {
        if let Some(ref endpoint) = self.browser.endpoint
            && !crate::net::is_websocket_scheme(endpoint)
        {
            // ~keep Do not echo the value, not even redacted. The endpoint is a capability
            // ~keep (its path or `?token=` grants control of the browser), this error's
            // ~keep Display reaches logs and API error bodies, and the field name is enough
            // ~keep for the caller to find it.
            return Err(CrawlError::invalid_config(
                "browser.endpoint must start with ws:// or wss://",
            ));
        }
        let headers = self.browser.endpoint_headers.as_ref();
        if self.browser.endpoint.is_none() && headers.is_some_and(|headers| !headers.is_empty()) {
            return Err(CrawlError::invalid_config(
                "browser.endpoint_headers needs browser.endpoint",
            ));
        }
        endpoint_header_map("browser", headers).map_err(CrawlError::invalid_config)?;
        if self.browser.backend == BrowserBackend::Native && self.browser.endpoint.is_some() {
            return Err(CrawlError::invalid_config(
                "browser.endpoint is only supported by the chromiumoxide backend",
            ));
        }
        Ok(())
    }

    fn validate_browser_launch(&self) -> Result<(), CrawlError> {
        if !self.launches_chrome_from_browser_config() {
            // ~keep The fetch logs that the launch options are ignored, as it does for
            // ~keep `browser_profile`; refusing the config here would contradict that.
            return Ok(());
        }
        check_chrome_args("browser", &self.browser.chrome_args).map_err(CrawlError::invalid_config)?;
        if let Some(ref path) = self.browser.chrome_path {
            check_chrome_executable("browser", path).map_err(CrawlError::invalid_config)?;
        }
        Ok(())
    }

    /// Whether any fetch can launch Chrome from `browser.chrome_path` and `browser.chrome_args`:
    /// not with an external endpoint or the native backend.
    // ~keep A shared browser pool does not count: scrapes and crawls use the pool's own
    // ~keep launch config, but `interact()` still launches Chrome from these fields.
    fn launches_chrome_from_browser_config(&self) -> bool {
        self.browser.endpoint.is_none() && self.browser.backend == BrowserBackend::Chromiumoxide
    }
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "config_endpoint_headers_tests.rs"]
mod endpoint_header_tests;
