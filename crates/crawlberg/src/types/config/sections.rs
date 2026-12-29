//! The nested config sections of [`super::CrawlConfig`]: content conversion and the
//! browser fallback.

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::credentials::ProxyConfig;
use super::primitives::{BrowserBackend, BrowserMode, BrowserWait, duration_ms, option_duration_ms};

/// Content extraction and conversion configuration.
///
/// Controls how HTML is converted to the output format. Uses
/// html-to-markdown-rs as the conversion engine for all formats
/// (markdown, plain text, djot).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
// ~keep The constructor of v1.10.3: the generated bindings keep it, and every field after it is
// ~keep optional there. Add a new field at the END of the struct and leave this list alone.
#[cfg_attr(
    alef,
    alef(legacy_constructor_fields = [
        "output_format",
        "preprocessing_preset",
        "remove_navigation",
        "remove_forms",
        "strip_tags",
        "preserve_tags",
        "exclude_selectors",
        "skip_images",
        "max_depth",
        "wrap",
        "wrap_width",
        "include_document_structure",
        "extract_metadata"
    ], constructor_history = [[
        "output_format", "preprocessing_preset", "remove_navigation", "remove_forms",
        "strip_tags", "preserve_tags", "exclude_selectors", "skip_images", "max_depth",
        "wrap", "wrap_width", "include_document_structure", "extract_metadata",
        "strip_newlines", "bullets", "list_indent_width", "strong_em_symbol",
        "compact_tables", "keep_inline_images_in", "keep_hidden"
    ]])
)]
pub struct ContentConfig {
    /// Output format: `"markdown"` (default), `"plain"`, `"djot"`.
    pub output_format: String,
    /// Preprocessing aggressiveness: `"minimal"`, `"standard"` (default), `"aggressive"`.
    ///
    /// - Minimal: only scripts/styles removed.
    /// - Standard: also removes nav, nav-hinted headers/footers/asides, forms.
    /// - Aggressive: removes all footers/asides unconditionally.
    pub preprocessing_preset: String,
    /// Remove navigation elements (nav, breadcrumbs, menus). Default: `true`.
    pub remove_navigation: bool,
    /// Remove form elements. Default: `true`.
    pub remove_forms: bool,
    /// HTML tag names to strip (render children only, remove the tag wrapper).
    /// Default: `[]`.
    #[serde(default)]
    pub strip_tags: Vec<String>,
    /// HTML tag names to preserve as raw HTML in output.
    #[serde(default)]
    pub preserve_tags: Vec<String>,
    /// CSS selectors for elements to exclude entirely (element + all content).
    ///
    /// Unlike `strip_tags` (which removes the wrapper but keeps children),
    /// excluded elements and all descendants are dropped. Supports CSS selectors:
    /// `.class`, `#id`, `[attribute]`, compound selectors.
    ///
    /// Default: `["noscript"]`. `<noscript>` fallback content (no-JS notices,
    /// tracking pixels, GTM iframes) is meant for browsers with JavaScript
    /// disabled, not for a markdown reader, and `strip_tags` cannot drop it —
    /// on `preprocessing_preset: "standard"` (crawlberg's only path) it only
    /// removes the wrapper and still renders the children. ~keep
    ///
    /// Example: `[".cookie-banner", "#ad-container", "[role='complementary']"]`
    pub exclude_selectors: Vec<String>,
    /// Skip image elements in output. Default: `false`.
    pub skip_images: bool,
    /// Max DOM traversal depth. Prevents stack overflow on deeply nested HTML. Content nested
    /// deeper is dropped and reported as a `DepthLimitExceeded` warning. `None` means 1024 in
    /// crawlberg, not the converter's own default of 64.
    pub max_depth: Option<usize>,
    /// Enable line wrapping. Default: `false`.
    pub wrap: bool,
    /// Wrap width when `wrap` is enabled. Default: `80`.
    pub wrap_width: usize,
    /// Include document structure tree in output. Default: `true`.
    pub include_document_structure: bool,
    /// Prepend a YAML frontmatter block (`title`, `description`, etc., extracted from
    /// `<head>`) to the markdown output. Default: `true`.
    ///
    /// This only controls the frontmatter text inside `markdown.content`. Crawlberg
    /// never reads `<head>` metadata back out of the converter's result -- `PageMetadata`
    /// is populated independently by `crate::html::metadata::extract_metadata` from the
    /// parsed DOM, so turning this off does not lose any metadata field. ~keep
    pub extract_metadata: bool,
    /// Replace paragraph source line breaks with spaces. Default: `false`.
    pub strip_newlines: bool,
    /// Markdown unordered-list markers, cycled by nesting level. Default: `"-*+"`.
    pub bullets: String,
    /// Spaces per nested list level. Default: `2`.
    pub list_indent_width: usize,
    /// Markdown emphasis marker: `"*"` (default) or `"_"`.
    pub strong_em_symbol: String,
    /// Render tables without column-width padding. Default: `false`.
    pub compact_tables: bool,
    /// HTML elements whose inline images stay images instead of alt text. Default: `[]`.
    pub keep_inline_images_in: Vec<String>,
    /// Keep hidden elements, including body templates, in converted output. Default: `false`.
    /// Scripts and styles remain excluded; explicit exclusions and image settings still apply.
    pub keep_hidden: bool,
    /// Append abbreviation titles in parentheses. Default: `true`.
    pub expand_abbreviations: bool,
    /// Escape literal Markdown metacharacters such as backticks and brackets. Default: `false`.
    pub escape_misc: bool,
    /// Escape literal asterisks in text. Default: `false`.
    pub escape_asterisks: bool,
    /// Include names and anchor tooltips of decorative linked SVG icons. Default: `true`.
    pub include_icon_labels: bool,
}

impl Default for ContentConfig {
    fn default() -> Self {
        Self {
            output_format: "markdown".to_owned(),
            preprocessing_preset: "standard".to_owned(),
            remove_navigation: true,
            remove_forms: true,
            strip_tags: Vec::new(),
            preserve_tags: Vec::new(),
            exclude_selectors: vec!["noscript".to_owned()],
            skip_images: false,
            max_depth: None,
            wrap: false,
            wrap_width: 80,
            strip_newlines: false,
            bullets: "-*+".to_owned(),
            list_indent_width: 2,
            strong_em_symbol: "*".to_owned(),
            compact_tables: false,
            keep_inline_images_in: Vec::new(),
            keep_hidden: false,
            expand_abbreviations: true,
            escape_misc: false,
            escape_asterisks: false,
            include_icon_labels: true,
            include_document_structure: true,
            extract_metadata: true,
        }
    }
}

/// Browser fallback configuration.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
// ~keep The constructor of v1.10.3 (unchanged through v1.11.1): the generated bindings keep it, and
// ~keep every field after it is optional there. Add a new field at the END of the struct and leave
// ~keep this list alone. `private_pipe` is skipped, so it is not in the list.
#[cfg_attr(
    alef,
    alef(legacy_constructor_fields = [
        "mode",
        "backend",
        "endpoint",
        "timeout",
        "overall_timeout",
        "shutdown_timeout",
        "wait",
        "wait_selector",
        "extra_wait",
        "proxy",
        "block_url_patterns",
        "eval_script",
        "robots_user_agent",
        "capture_network_events",
        "session_affinity",
        "chrome_path",
        "chrome_args"
    ], constructor_history = [[
        "mode", "backend", "endpoint", "timeout", "overall_timeout", "shutdown_timeout",
        "wait", "wait_selector", "extra_wait", "proxy", "block_url_patterns", "eval_script",
        "robots_user_agent", "capture_network_events", "session_affinity", "chrome_path",
        "chrome_args", "scroll_containers", "dom_quiet_window"
    ], [
        "mode", "backend", "endpoint", "timeout", "overall_timeout", "shutdown_timeout",
        "wait", "wait_selector", "extra_wait", "proxy", "block_url_patterns", "eval_script",
        "robots_user_agent", "capture_network_events", "session_affinity", "chrome_path",
        "chrome_args", "scroll_containers", "dom_quiet_window", "dom_quiet_cap"
    ]])
)]
pub struct BrowserConfig {
    /// When to use the headless browser fallback.
    pub mode: BrowserMode,
    /// Browser backend used to render JavaScript-heavy pages.
    pub backend: BrowserBackend,
    /// CDP WebSocket endpoint for connecting to an external browser instance.
    /// Crawlberg disconnects during teardown but never closes the external browser process. <!-- ~keep -->
    #[cfg_attr(alef, alef(sensitive))]
    pub endpoint: Option<String>,
    /// Timeout for browser page load and rendering (in milliseconds when serialized).
    #[serde(with = "duration_ms")]
    pub timeout: Duration,
    /// Overall deadline for a single browser fetch, covering browser launch (or
    /// page acquisition from a shared pool), page setup, navigation, rendering,
    /// screenshot capture, and every retry of the fetch. Must exceed `timeout`
    /// to leave room for launch and setup overhead; a fetch that has not
    /// returned within this deadline fails with a timeout error (in
    /// milliseconds when serialized). The wait for the delay of the domain
    /// (`rate_limit_ms`) is not counted, so a delay longer than this deadline
    /// does not fail the page. A scrape with the native backend is not bounded
    /// by this deadline.
    ///
    /// Shutdown/teardown is governed separately by `shutdown_timeout` and is
    /// not counted against this deadline: an already-computed result is
    /// delivered to the caller without waiting for the browser process to
    /// exit.
    #[serde(with = "duration_ms")]
    pub overall_timeout: Duration,
    /// How long to wait for the browser process to close and exit cleanly
    /// during teardown before the process is forcibly killed (in milliseconds
    /// when serialized).
    #[serde(with = "duration_ms")]
    pub shutdown_timeout: Duration,
    /// Wait strategy after browser navigation.
    pub wait: BrowserWait,
    /// CSS selector to wait for when `wait` is `Selector`.
    pub wait_selector: Option<String>,
    /// Extra time to wait after the wait condition is met.
    ///
    /// The default `network_idle` wait returns once the page has loaded and its DOM has been
    /// unchanged for `dom_quiet_window` (at most `dom_quiet_cap`, and never past `timeout`, counted
    /// from the start of the navigation). An app that draws after a longer quiet period needs
    /// a larger `dom_quiet_window` or `extra_wait`; for
    /// example `3000` waits three more seconds.
    #[serde(default, with = "option_duration_ms")]
    pub extra_wait: Option<Duration>,
    /// Proxy for browser fetches. Overrides `CrawlConfig.proxy` when set.
    /// Native backend supports http/https only (no SOCKS5).
    #[serde(default)]
    pub proxy: Option<ProxyConfig>,
    /// URL patterns to block before the network request fires. Supports `*`
    /// wildcards. Useful for skipping ads/analytics/large images. Honored by
    /// both browser backends.
    #[serde(default)]
    pub block_url_patterns: Vec<String>,
    /// JavaScript snippet evaluated after navigation completes.
    ///
    /// Scraping captures the native backend result in `ScrapeResult.browser.eval_result`.
    /// Interactions run this script before page actions on both browser backends but do
    /// not include the script result in `InteractionResult`.
    #[serde(default)]
    #[cfg_attr(alef, alef(sensitive))]
    pub eval_script: Option<String>,
    /// User-agent used when fetching robots.txt. Defaults to `BrowserConfig.user_agent`
    /// (or crawlberg's default) if unset. Native only.
    #[serde(default)]
    pub robots_user_agent: Option<String>,
    /// Capture the full network event stream into the result. Default false
    /// (only the document event is captured). Native only.
    #[serde(default)]
    pub capture_network_events: bool,
    /// Enable session affinity: reuse chromiumoxide Pages for same-domain
    /// requests so cookies + fingerprint + solved challenges persist.
    /// Default: true. Session reuse requires `CrawlConfig.browser_session_pool` alongside a browser pool.
    /// Without a session pool, or when false, each request gets a fresh Page.
    pub session_affinity: bool,
    /// Chrome or Chromium executable to launch. When set, crawlberg launches only this
    /// binary, and a path that is missing or not executable is an error that names the
    /// path; crawlberg never falls back to a different Chrome. When unset, crawlberg uses
    /// the `CHROME` environment variable, then searches the machine for an installed Chrome,
    /// Chromium or Edge. Chromiumoxide backend only: ignored, with a warning, when `endpoint`
    /// is set, with the native backend, and by scrapes and crawls that use a shared browser pool.
    pub chrome_path: Option<PathBuf>,
    /// Extra Chrome command-line flags, each written as `--flag` or `--flag=value`, for example
    /// `--user-agent=...`. A flag here replaces a crawlberg default flag of the same name
    /// (`--lang=fr` replaces crawlberg's `--lang=en_US`). Rejected: an entry that does not
    /// start with `--`, a flag name with an uppercase letter (Chrome flag names are lowercase),
    /// a flag named twice, and `--headless`, `--remote-debugging-port` and `--user-data-dir`,
    /// which crawlberg sets itself to run Chrome. Set this only from trusted configuration,
    /// like `proxy`: flags such as `--proxy-server` and `--host-resolver-rules` send Chrome's
    /// traffic around the `ssrf` policy. Chromiumoxide backend only: ignored, with a warning,
    /// when `endpoint` is set, with the native backend, and by scrapes and crawls that use a
    /// shared browser pool.
    #[cfg_attr(alef, alef(sensitive))]
    pub chrome_args: Vec<String>,
    /// Launch Chrome on a private debugging pipe, not on a debugging port. Default: `false`.
    /// With `true`, the launched Chrome listens on no TCP port, and it exits when the last
    /// process that holds the pipe ends: the process that started it, and any process which
    /// that one forked without `exec`. Unix only: on Windows the launch uses the debugging
    /// port. Chromiumoxide backend only: ignored, with a warning, when `endpoint` is set and
    /// with the native backend. A browser pool that the engine creates takes this key. A browser
    /// pool that the caller supplies uses its own `private_pipe` setting for scrapes and crawls,
    /// and this key is then ignored for them; a warning says so when this key is `true` and the
    /// launch options of the pool are different. `interact` launches its own Chrome and takes
    /// this key.
    // ~keep Not in the generated bindings: a new constructor argument is source-breaking in PHP,
    // ~keep Python, WebAssembly, Java, Swift, Dart and Zig with alef 0.109.1. Remove the skip with
    // ~keep the alef release that keeps the old constructors (xberg-io/alef#544).
    #[cfg_attr(alef, alef(skip))]
    pub private_pipe: bool,
    /// Scroll overflowing scroll containers (not only the window) and keep the items that a
    /// virtualised list mounts as they pass through view, so the page that is read holds items
    /// beyond the first screen. Default: `false`.
    ///
    /// Runs once after the page is ready and `extra_wait` has elapsed, bounded to 8 containers,
    /// 200 steps and 5 seconds in total. Each container is scrolled by 80% of its height per step
    /// and the items of its most repetitive child list are collected, keyed by `id`, `data-index`,
    /// `data-key`, `data-id`, `aria-posinset` or `aria-rowindex` when present and otherwise by
    /// text when it is unique among the rendered items, else by position and text. Only
    /// containers whose child list repeats an element are considered, most repetitive first. The list is rewritten, in position order, only when items were unmounted
    /// while scrolling and items beyond the first screen were seen; a list that keeps all its
    /// items mounted is left as it is. Best effort: it does not follow lists that load data over
    /// the network slower than about 100 ms per step, does not reach lists inside iframes or
    /// shadow roots, and a rewrite replaces the element children of the list. Lists that recycle
    /// their DOM nodes (reusing the same elements with new content) are not collected, and
    /// scrolling can trigger infinite-scroll load-more requests. When the step, item or time
    /// budget stops the scroll, the items collected so far are kept and a warning is logged.
    /// Chromiumoxide backend only.
    #[serde(default)]
    pub scroll_containers: bool,
    /// How long the DOM must stay unchanged after page load for `network_idle` to return,
    /// in milliseconds when serialized. Default: 150 ms. Every mutation restarts this window;
    /// the whole wait stays bounded to `dom_quiet_cap` and the remaining navigation timeout.
    /// A page whose first delayed render follows a longer quiet gap needs a larger value
    /// or `extra_wait`. Chromiumoxide backend only.
    #[serde(with = "duration_ms")]
    pub dom_quiet_window: Duration,
    /// Maximum time spent waiting for DOM quiet after page load, in milliseconds when serialized.
    /// Default: 4000 ms. Lower this for pages with continuous mutations; zero skips the quiet wait.
    /// The remaining navigation timeout also bounds this wait, independently of the quiet window.
    /// Chromiumoxide backend only.
    #[serde(with = "duration_ms")]
    pub dom_quiet_cap: Duration,
    /// Headers sent with the WebSocket handshake to `endpoint`, for a server that takes its
    /// token as a header. Each entry is one `Name: value` line, for example
    /// `Authorization: Bearer <token>`. Default: none.
    ///
    /// The values are credentials. They are sent to `endpoint` only: a redirect is an error, and
    /// no `log` or `tracing` record carries them. A `browser_pool` that the caller supplies
    /// connects with its own `BrowserPoolConfig::endpoint_headers`, not with these.
    ///
    /// Over `ws://` the values travel in cleartext: use a `wss://` endpoint unless you trust the
    /// network. A `wss://` certificate is checked by the platform's verifier, and a `wss://`
    /// endpoint is refused on Android.
    ///
    /// Rejected: headers without `endpoint`, an entry with no colon, a name or value that HTTP
    /// does not allow, a name given twice (in any case), and the names the handshake sets itself (`Host`,
    /// `Connection`, `Upgrade`, `Content-Length`, `Transfer-Encoding` and `Sec-WebSocket-*`).
    /// Chromiumoxide backend only.
    #[serde(deserialize_with = "header_lines")]
    #[cfg_attr(alef, alef(sensitive))]
    pub endpoint_headers: Vec<String>,
}

impl std::fmt::Debug for BrowserConfig {
    /// Redacted: a CDP `endpoint` is itself the capability (the GUID in
    /// `ws://host:9222/devtools/browser/<GUID>` drives the browser), so only its scheme, host
    /// and port print, and an endpoint that does not parse prints as `***`. `endpoint_headers`
    /// prints each entry as `***`. `eval_script` prints as `***` with its length, because a script can embed a token. `proxy` redacts
    /// its own secrets. `chrome_args` prints as a count, because a flag value such as
    /// `--proxy-server=http://user:password@host` can carry a credential. The exhaustive
    /// destructure makes a new field a compile error here, not a silent gap.
    // ~keep alef extracts public inherent AND trait-impl methods; `Formatter` has no
    // binding representation, so without this the surface fails generation with
    // lossy_sanitized_surface.
    #[cfg_attr(alef, alef(skip))]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            mode,
            backend,
            endpoint,
            timeout,
            overall_timeout,
            shutdown_timeout,
            wait,
            wait_selector,
            extra_wait,
            proxy,
            block_url_patterns,
            eval_script,
            robots_user_agent,
            capture_network_events,
            session_affinity,
            chrome_path,
            chrome_args,
            private_pipe,
            scroll_containers,
            dom_quiet_window,
            dom_quiet_cap,
            endpoint_headers,
        } = self;
        f.debug_struct("BrowserConfig")
            .field("mode", mode)
            .field("backend", backend)
            .field(
                "endpoint",
                &endpoint.as_deref().map(crate::net::redact::redact_url_to_origin),
            )
            .field("timeout", timeout)
            .field("overall_timeout", overall_timeout)
            .field("shutdown_timeout", shutdown_timeout)
            .field("wait", wait)
            .field("wait_selector", wait_selector)
            .field("extra_wait", extra_wait)
            .field("proxy", proxy)
            .field("block_url_patterns", block_url_patterns)
            .field(
                "eval_script",
                &eval_script.as_deref().map(crate::net::redact::redacted_text),
            )
            .field("robots_user_agent", robots_user_agent)
            .field("capture_network_events", capture_network_events)
            .field("session_affinity", session_affinity)
            .field("chrome_path", chrome_path)
            .field("chrome_args", &format_args!("{} flags", chrome_args.len()))
            .field("private_pipe", private_pipe)
            .field("scroll_containers", scroll_containers)
            .field("dom_quiet_window", dom_quiet_window)
            .field("dom_quiet_cap", dom_quiet_cap)
            .field("endpoint_headers", &vec!["***"; endpoint_headers.len()])
            .finish()
    }
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            mode: BrowserMode::Auto,
            backend: BrowserBackend::Chromiumoxide,
            endpoint: None,
            timeout: Duration::from_secs(30),
            overall_timeout: Duration::from_secs(60),
            shutdown_timeout: Duration::from_secs(5),
            wait: BrowserWait::default(),
            wait_selector: None,
            extra_wait: None,
            proxy: None,
            block_url_patterns: Vec::new(),
            eval_script: None,
            robots_user_agent: None,
            capture_network_events: false,
            session_affinity: true,
            chrome_path: None,
            chrome_args: Vec::new(),
            private_pipe: false,
            scroll_containers: false,
            dom_quiet_window: Duration::from_millis(150),
            dom_quiet_cap: Duration::from_secs(4),
            endpoint_headers: Vec::new(),
        }
    }
}

/// Read `BrowserConfig::endpoint_headers` without quoting a refused input: serde names the
/// value it did not expect, and here that value can be the credential.
fn header_lines<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    serde_json::from_value(value)
        .map_err(|_| serde::de::Error::custom("endpoint_headers must be a list of `Name: value` strings"))
}

/// Headers that the WebSocket handshake writes itself, or that would change how the server
/// reads the request.
const HANDSHAKE_HEADERS: [&str; 5] = ["host", "connection", "upgrade", "content-length", "transfer-encoding"];

/// Check `BrowserConfig::endpoint_headers` and build the headers of the handshake. `section`
/// names the config that holds the list, as for [`check_chrome_args`].
/// ~keep An error identifies an entry by index and renders none of it: a mistyped line can put
/// ~keep the secret anywhere. Only a name from the fixed handshake list is printed.
// ~keep Shared by `CrawlConfig::validate` and `browser_pool::connect_endpoint`, because the
// ~keep Rust-only `BrowserPoolConfig` never passes through `validate`.
pub(crate) fn endpoint_header_map(section: &str, lines: &[String]) -> Result<HeaderMap, String> {
    let mut map = HeaderMap::new();
    for (index, line) in lines.iter().enumerate() {
        let entry = format!("{section}.endpoint_headers[{index}]");
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| format!("{entry} is not a `Name: value` line"))?;
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("{entry} holds a name that is not a valid HTTP header name"))?;
        if HANDSHAKE_HEADERS.contains(&name.as_str()) || name.as_str().starts_with("sec-websocket-") {
            // ~keep The part after `sec-websocket-` is the caller's text, so it is not printed.
            let owned = if HANDSHAKE_HEADERS.contains(&name.as_str()) {
                name.as_str()
            } else {
                "a Sec-WebSocket-* header"
            };
            return Err(format!("{entry} must not set {owned}; the WebSocket handshake owns it"));
        }
        let mut value = HeaderValue::from_str(value.trim_matches([' ', '\t']))
            .map_err(|_| format!("{entry} holds a value that HTTP does not allow"))?;
        value.set_sensitive(true);
        if map.insert(name, value).is_some() {
            return Err(format!("{entry} names a header that an earlier entry already set"));
        }
    }
    Ok(map)
}

/// Chrome flags that the launch itself sets and a caller must not repeat: two values for
/// one of these reach Chrome in no fixed order.
pub(crate) const LAUNCH_OWNED_CHROME_SWITCHES: [&str; 3] = ["headless", "remote-debugging-port", "user-data-dir"];

/// The switch name of a Chrome flag: `--lang=fr` and `lang` both name `lang`.
pub(crate) fn chrome_switch_name(arg: &str) -> &str {
    let key = arg.strip_prefix("--").unwrap_or(arg);
    key.split_once('=').map_or(key, |(name, _)| name)
}

/// Check the entries of `BrowserConfig::chrome_args`: each is `--name` or `--name=value`, with a
/// lowercase name that is not one of [`LAUNCH_OWNED_CHROME_SWITCHES`] and appears only once.
/// `section` names the config that holds the list (`browser` or `BrowserPoolConfig`), so the
/// error names the configuration key the caller wrote.
/// ~keep Errors identify a rejected entry by index without rendering it because the caller's
/// ~keep flag name or value can contain a secret.
// ~keep Shared by `CrawlConfig::validate` and the launch helper in `browser_pool.rs`, for the
// ~keep same reason as `check_chrome_executable` below.
pub(crate) fn check_chrome_args(section: &str, chrome_args: &[String]) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for (index, arg) in chrome_args.iter().enumerate() {
        // ~keep Only `--name` and `--name=value` are flags. Anything else would be turned
        // ~keep into a stray `--x` flag (`["--user-agent", "x"]`), or would dodge the
        // ~keep checks below with a single-dash spelling. A bare `--` ends Chrome's switch
        // ~keep parsing and turns every later flag into a URL to open.
        let key = arg.strip_prefix("--").unwrap_or_default();
        let name = chrome_switch_name(key);
        if name.is_empty() || key.starts_with('-') {
            return Err(format!(
                "{section}.chrome_args entry at index {index} must start with -- followed by a flag name; \
                 write a flag with a value as --flag=value"
            ));
        }
        // ~keep Chrome lowercases switch names on Windows and not elsewhere, so a mixed-case
        // ~keep name would collide with a default or reserved flag on one platform only.
        // ~keep Refusing it keeps the exact comparisons below true on every platform.
        if name.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(format!(
                "{section}.chrome_args entry at index {index} must name the flag in lowercase, as Chrome does"
            ));
        }
        // ~keep chromiumoxide keeps launch flags in a HashMap, so two values for one
        // ~keep switch reach Chrome in no fixed order and either could win.
        if LAUNCH_OWNED_CHROME_SWITCHES.contains(&name) {
            return Err(format!(
                "{section}.chrome_args must not set --{name}; crawlberg sets it to run Chrome"
            ));
        }
        if !seen.insert(name) {
            return Err(format!(
                "{section}.chrome_args entry at index {index} duplicates an earlier flag"
            ));
        }
    }
    Ok(())
}

/// Check that `path` names an executable file, for the `chrome_path` of `section`.
///
/// The error names the path, so a caller can tell a typo from a permission problem.
// ~keep Shared by `CrawlConfig::validate` and the launch helper in `browser_pool.rs`: the
// ~keep Rust-only `BrowserPoolConfig` never passes through `validate`, and chromiumoxide's
// ~keep own spawn error for a missing binary does not name the path.
pub(crate) fn check_chrome_executable(section: &str, path: &Path) -> Result<(), String> {
    let metadata = std::fs::metadata(path)
        .map_err(|e| format!("{section}.chrome_path '{}' cannot be used: {e}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("{section}.chrome_path '{}' is not a file", path.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(format!("{section}.chrome_path '{}' is not executable", path.display()));
        }
    }
    Ok(())
}

/// Warn that `chrome_path` and `chrome_args` have no effect on this fetch, when either is set,
/// and that `private_pipe` has none, when it is on.
/// `reason` completes the sentence "... are ignored when ...". The warning gives the number of
/// flags, not their values, for the reason given on the `Debug` impl of `BrowserConfig`.
#[cfg(any(feature = "browser-chromiumoxide", feature = "browser-native"))]
pub(crate) fn warn_ignored_launch_options(browser: &BrowserConfig, reason: &str) {
    if browser.chrome_path.is_some() || !browser.chrome_args.is_empty() {
        tracing::warn!(
            chrome_path = ?browser.chrome_path,
            chrome_args = %format!("{} flags", browser.chrome_args.len()),
            "browser.chrome_path and browser.chrome_args are ignored when {reason}"
        );
    }
    if browser.private_pipe {
        tracing::warn!("browser.private_pipe is ignored when {reason}");
    }
}

/// Create a uniquely named file that `check_chrome_executable` accepts, for tests that need a
/// `chrome_path` without a real Chrome. The caller removes it.
#[cfg(test)]
pub(crate) fn executable_temp_file(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "crawlberg-fake-chrome-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, b"#!/bin/sh\nexit 1\n").expect("the fake chrome file must be writable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("the fake chrome file must be chmod-able");
    }
    path
}
