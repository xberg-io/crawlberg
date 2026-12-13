use serde::{Deserialize, Serialize};

// ~keep CrawlPageResult is only referenced inside CrawlEvent, which is not compiled on wasm32.
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use super::CrawlPageResult;

/// The classification of a link.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum LinkType {
    /// A link to the same domain.
    #[default]
    Internal,
    /// A link to a different domain.
    External,
    /// A link into the page it is on: its address without the fragment is the page address (e.g., `#section`).
    Anchor,
    /// A link to a downloadable document (PDF, DOC, etc.).
    Document,
}

impl std::fmt::Display for LinkType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Internal => write!(f, "internal"),
            Self::External => write!(f, "external"),
            Self::Anchor => write!(f, "anchor"),
            Self::Document => write!(f, "document"),
        }
    }
}

/// Information about a link found on a page.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
// ~keep The constructor of v1.10.3: the generated bindings keep it, and every field after it is
// ~keep optional there. Add a new field at the END of the struct and leave this list alone.
#[cfg_attr(
    alef,
    alef(legacy_constructor_fields = ["url", "text", "link_type", "rel", "nofollow"])
)]
pub struct LinkInfo {
    /// The resolved URL of the link.
    pub url: String,
    /// The visible text of the link.
    pub text: String,
    /// The classification of the link.
    pub link_type: LinkType,
    /// The `rel` attribute value, if present.
    pub rel: Option<String>,
    /// Whether the link has `rel="nofollow"`.
    pub nofollow: bool,
    /// Link address resolved against the page's base without changing path spelling.
    /// Percent escapes, Unicode, spaces, backslashes and dot segments are preserved.
    /// URL credentials are removed. <!-- ~keep -->
    #[serde(default)]
    pub original_url: String,
}

/// The source of an image reference.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ImageSource {
    /// An `<img>` tag.
    #[default]
    Img,
    /// A `<source>` tag inside `<picture>`.
    PictureSource,
    /// An `og:image` meta tag.
    #[serde(rename = "og:image")]
    OgImage,
    /// A `twitter:image` meta tag.
    #[serde(rename = "twitter:image")]
    TwitterImage,
}

impl std::fmt::Display for ImageSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Img => write!(f, "img"),
            Self::PictureSource => write!(f, "picture_source"),
            Self::OgImage => write!(f, "og:image"),
            Self::TwitterImage => write!(f, "twitter:image"),
        }
    }
}

/// Information about an image found on a page.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ImageInfo {
    /// The image URL.
    pub url: String,
    /// The alt text, if present.
    pub alt: Option<String>,
    /// The width attribute, if present and parseable.
    pub width: Option<u32>,
    /// The height attribute, if present and parseable.
    pub height: Option<u32>,
    /// The source of the image reference.
    pub source: ImageSource,
}

/// The type of a feed (RSS, Atom, or JSON Feed).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FeedType {
    /// RSS feed.
    #[default]
    Rss,
    /// Atom feed.
    Atom,
    /// JSON Feed.
    JsonFeed,
}

/// Information about a feed link found on a page.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FeedInfo {
    /// The feed URL.
    pub url: String,
    /// The feed title, if present.
    pub title: Option<String>,
    /// The type of feed.
    pub feed_type: FeedType,
}

/// A JSON-LD structured data entry found on a page.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct JsonLdEntry {
    /// The `@type` value from the JSON-LD object.
    pub schema_type: String,
    /// The `name` value, if present.
    pub name: Option<String>,
    /// The raw JSON-LD string.
    pub raw: String,
}

/// Information about a cookie that a crawled page set.
///
/// A crawl result gives `domain` and `path` as the browser stores the cookie, so a cookie has
/// the same fields whether an HTTP fetch or the browser received it.
#[derive(Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CookieInfo {
    /// The cookie name.
    pub name: String,
    /// The cookie value.
    #[cfg_attr(alef, alef(sensitive))]
    pub value: String,
    /// The hosts that get the cookie back. A host-only cookie (no `Domain` attribute) has the
    /// host that set it, such as `example.com`. A domain cookie has its domain with a leading
    /// dot, such as `.example.com`. A `Domain` equal to an IP address or a one-label host gives
    /// a host-only cookie.
    pub domain: Option<String>,
    /// The path that gets the cookie back: the `Path` attribute when it starts with `/`,
    /// otherwise the directory of the page that set the cookie (RFC 6265 default path).
    pub path: Option<String>,
}

#[cfg(not(target_arch = "wasm32"))]
impl CookieInfo {
    /// Replace the `Domain` and `Path` attributes in `domain` and `path` with the values the
    /// type documents, for a cookie that `host` set on a page at `page_path`.
    pub(crate) fn with_stored_scope(mut self, host: &str, page_path: &str) -> Self {
        let host = host.to_ascii_lowercase();
        let attribute = self
            .domain
            .as_deref()
            .map(|domain| domain.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|domain| !domain.is_empty());
        let no_registrable_domain = host.parse::<std::net::IpAddr>().is_ok() || !host.contains('.');
        self.domain = Some(match attribute {
            Some(domain) if !(domain == host && no_registrable_domain) => format!(".{domain}"),
            _ => host,
        });
        if !self.path.as_deref().is_some_and(|path| path.starts_with('/')) {
            let default_path = page_path
                .rsplit_once('/')
                .map(|(directory, _)| directory)
                .filter(|directory| directory.starts_with('/'))
                .unwrap_or("/");
            self.path = Some(default_path.to_owned());
        }
        self
    }
}

/// A cookie carried between Chromiumoxide pages in one redirect chain.
///
/// This stays separate from [`CookieInfo`]: CDP's expiry, SameSite, partition and host-scope
/// metadata are browser-jar state, while `CookieInfo` is the public response shape shared by
/// every fetch backend. ~keep
#[derive(Clone)]
pub(crate) struct BrowserCookie {
    #[cfg(feature = "browser-chromiumoxide")]
    pub(crate) params: chromiumoxide::cdp::browser_protocol::network::CookieParam,
}

impl std::fmt::Debug for BrowserCookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[cfg(feature = "browser-chromiumoxide")]
        {
            let mut debug = f.debug_struct("BrowserCookie");
            debug
                .field("name", &self.params.name)
                .field(
                    "value",
                    &(!self.params.value.is_empty()).then_some(crate::net::redact::REDACTED_PLACEHOLDER),
                )
                .field("domain", &self.params.domain)
                .field("path", &self.params.path)
                .field("secure", &self.params.secure)
                .field("http_only", &self.params.http_only)
                .field("same_site", &self.params.same_site)
                .field("partition_key", &self.params.partition_key);
            debug.finish()
        }
        #[cfg(not(feature = "browser-chromiumoxide"))]
        {
            f.debug_struct("BrowserCookie").finish()
        }
    }
}

impl std::fmt::Debug for CookieInfo {
    /// Redacted: a cookie value is often a session credential, and the engine sends
    /// these cookies back on later browser fetches. Shows whether a value is set, never
    /// the value itself.
    // ~keep alef extracts public inherent AND trait-impl methods; `Formatter` has no
    // binding representation, so without this the surface fails generation with
    // lossy_sanitized_surface.
    #[cfg_attr(alef, alef(skip))]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            name,
            value,
            domain,
            path,
        } = self;
        f.debug_struct("CookieInfo")
            .field("name", name)
            .field(
                "value",
                &(!value.is_empty()).then_some(crate::net::redact::REDACTED_PLACEHOLDER),
            )
            .field("domain", domain)
            .field("path", path)
            .finish()
    }
}

/// A downloaded asset from a page.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct DownloadedAsset {
    /// The original URL of the asset.
    pub url: String,
    /// The SHA-256 content hash of the asset.
    pub content_hash: String,
    /// The MIME type from the Content-Type header.
    pub mime_type: Option<String>,
    /// The size of the asset in bytes.
    pub size: usize,
    /// The category of the asset.
    pub asset_category: AssetCategory,
    /// The HTML tag that referenced this asset (e.g., "link", "script", "img").
    pub html_tag: Option<String>,
}

/// The category of a downloaded asset.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AssetCategory {
    /// A document file (PDF, DOC, etc.).
    Document,
    /// An image file.
    #[default]
    Image,
    /// An audio file.
    Audio,
    /// A video file.
    Video,
    /// A font file.
    Font,
    /// A CSS stylesheet.
    Stylesheet,
    /// A JavaScript file.
    Script,
    /// An archive file (ZIP, TAR, etc.).
    Archive,
    /// A data file (JSON, XML, CSV, etc.).
    Data,
    /// An unrecognized asset type.
    Other,
}

impl std::fmt::Display for AssetCategory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Document => write!(f, "document"),
            Self::Image => write!(f, "image"),
            Self::Audio => write!(f, "audio"),
            Self::Video => write!(f, "video"),
            Self::Font => write!(f, "font"),
            Self::Stylesheet => write!(f, "stylesheet"),
            Self::Script => write!(f, "script"),
            Self::Archive => write!(f, "archive"),
            Self::Data => write!(f, "data"),
            Self::Other => write!(f, "other"),
        }
    }
}

/// An event emitted during a streaming crawl operation.
///
/// Not available on `wasm32` targets — streaming requires native concurrency
/// primitives (tokio channels, `JoinSet`) that are not supported on wasm32.
///
/// Delivered to bindings through each target's native streaming idiom.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CrawlEvent {
    /// A single page has been crawled.
    ///
    /// A link whose redirect lands on a URL the crawl already queued or visited gets no event of
    /// its own: it is requested, then dropped as a duplicate of the destination, which is reported
    /// once under its own URL. The request count can therefore exceed the event count.
    Page {
        /// The crawled page result. Shared with any other consumer of the page
        /// (another event sink, for example), so consuming an event costs a
        /// reference-count bump rather than a copy of the page.
        result: Arc<CrawlPageResult>,
    },
    /// An error occurred while crawling a URL.
    Error {
        /// The URL that failed.
        url: String,
        /// The error message.
        error: String,
    },
    /// The crawl has completed.
    Complete {
        /// Total number of pages crawled.
        pages_crawled: usize,
    },
}

#[cfg(not(target_arch = "wasm32"))]
impl Default for CrawlEvent {
    fn default() -> Self {
        Self::Complete { pages_crawled: 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ~keep LinkType and AssetCategory must use the plain derived Debug (matching sibling
    // enums like ImageSource and FeedType), not a Display-delegating one. Generated e2e
    // assertions across every binding format the value and check for the exact Rust variant
    // identifier (e.g. "Anchor", "Document"); a Debug impl that lowercases via Display breaks
    // that contract even though `PartialEq` comparisons in production code never notice.
    #[test]
    fn link_type_debug_matches_variant_identifier() {
        assert_eq!(format!("{:?}", LinkType::Anchor), "Anchor");
        assert_eq!(format!("{:?}", LinkType::Document), "Document");
        assert_eq!(format!("{:?}", LinkType::Internal), "Internal");
        assert_eq!(format!("{:?}", LinkType::External), "External");
    }

    #[test]
    fn asset_category_debug_matches_variant_identifier() {
        assert_eq!(format!("{:?}", AssetCategory::Image), "Image");
        assert_eq!(format!("{:?}", AssetCategory::Document), "Document");
    }
}
