//! Per-URL results streamed by the batch APIs.

use serde::{Deserialize, Serialize};

use super::{CrawlResult, ScrapeResult};

/// One finished `batch_scrape` item, delivered as soon as that URL completes.
///
/// Exactly one of [`Self::result`] and [`Self::error`] is present.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ScrapeBatchItem {
    /// The URL this item belongs to.
    pub url: String,
    /// The scrape result, absent when the URL failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<ScrapeResult>,
    /// The failure for this URL, absent when it succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One finished `batch_crawl` item, delivered as soon as that URL completes.
///
/// Exactly one of [`Self::result`] and [`Self::error`] is present.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct CrawlBatchItem {
    /// The URL this item belongs to.
    pub url: String,
    /// The crawl result, absent when the URL failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<CrawlResult>,
    /// The failure for this URL, absent when it succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
