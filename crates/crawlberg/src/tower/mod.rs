//! Tower-based service stack for HTTP request processing.
//!
//! Provides composable middleware layers following the Tower Service pattern,
//! consistent with liter-llm and xberg.
//!
//! The Tower service stack (cache, rate_limit, service layers) requires `Send` bounds and is
//! not available on `wasm32` targets. `ua_rotation` builds everywhere: its round-robin picker
//! is shared, and only its Tower layer is native-only.

#[cfg(not(target_arch = "wasm32"))]
mod cache;
#[cfg(not(target_arch = "wasm32"))]
mod rate_limit;
#[cfg(not(target_arch = "wasm32"))]
mod service;
#[cfg(not(target_arch = "wasm32"))]
mod tracing_layer;
mod types;
mod ua_rotation;

#[cfg(not(target_arch = "wasm32"))]
pub use cache::CrawlCacheLayer;
#[cfg(not(target_arch = "wasm32"))]
pub use rate_limit::PerDomainRateLimitLayer;
#[cfg(not(target_arch = "wasm32"))]
pub use service::HttpFetchService;
#[cfg(not(target_arch = "wasm32"))]
pub use tracing_layer::CrawlTracingLayer;
#[cfg(not(target_arch = "wasm32"))]
pub use types::CrawlRequest;
#[cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "browser-chromiumoxide", feature = "browser-native", test)
))]
pub use types::Landing;
pub use types::{BodyText, CrawlResponse, ResponseBody};
pub use ua_rotation::UaRotation;
