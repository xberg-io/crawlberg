//! Public types used across the crawlberg crate.

pub mod antibot;
#[cfg(not(target_arch = "wasm32"))]
mod batch_results;
mod builder;
mod bypass;
mod config;
mod discovery;
mod dispatch;
mod metadata;
mod results;
#[cfg(not(target_arch = "wasm32"))]
mod streaming;

#[cfg(not(target_arch = "wasm32"))]
pub use antibot::{AntibotStrategy, Decision};
#[cfg(not(target_arch = "wasm32"))]
pub use batch_results::{CrawlBatchItem, ScrapeBatchItem};
pub use builder::{CrawlConfigBuilder, DispatchProfileBuilder};
pub use bypass::{BypassBody, BypassProvider, BypassResponse, DynBypassProvider};
#[cfg(all(test, feature = "browser-chromiumoxide"))]
pub(crate) use config::executable_temp_file;
#[cfg(any(feature = "browser-chromiumoxide", feature = "browser-native"))]
pub(crate) use config::warn_ignored_launch_options;
pub use config::{
    AuthConfig, BrowserBackend, BrowserConfig, BrowserMode, BrowserWait, ContentConfig, ContentFilterKind, CrawlConfig,
    CrawlStrategyKind, DocumentContentEncoding, ExtractionMeta, ProxyConfig, UNTRUSTED_CALLER_FORBIDDEN_FIELDS,
    reject_untrusted_fields,
};
#[cfg(feature = "browser-chromiumoxide")]
pub(crate) use config::{check_chrome_args, check_chrome_executable, chrome_switch_name, endpoint_header_map};
pub(crate) use discovery::BrowserCookie;
#[cfg(not(target_arch = "wasm32"))]
pub use discovery::CrawlEvent;
pub use discovery::{
    AssetCategory, CookieInfo, DownloadedAsset, FeedInfo, FeedType, ImageInfo, ImageSource, JsonLdEntry, LinkInfo,
    LinkType,
};
pub use dispatch::{
    AttemptOutcome, BudgetExhausted, DispatchProfile, DomainObservation, DomainRecommendation, DomainStatePort,
    DynDomainStatePort, DynEscalationBudget, DynRetryPolicy, DynWafClassifier, EscalationBudget, EscalationReason,
    EscalationStrategy, ObservedOutcome, RetryDirective, RetryPolicy, Tier, WafClassifier, WafClassifyError, WafSignal,
};
pub use metadata::{ArticleMetadata, FaviconInfo, HeadingInfo, HreflangEntry, PageMetadata, ResponseMeta};
pub use results::{
    ActionResult, BrowserExtras, CachedPage, CrawlPageResult, CrawlResult, DownloadedDocument, InteractionResult,
    MapResult, MarkdownResult, ScrapeResult, SitemapUrl, WafBlockDetails,
};
// ~keep Crate-internal: `CrawlOutcome` is `CrawlResult::new`'s parameter struct, not part of
// ~keep the binding surface alef generates from this module.
pub(crate) use results::CrawlOutcome;
#[cfg(not(target_arch = "wasm32"))]
pub use streaming::{BatchCrawlStreamRequest, CrawlStreamRequest};
