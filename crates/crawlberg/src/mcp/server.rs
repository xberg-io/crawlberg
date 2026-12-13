//! Crawlberg MCP server implementation.
//!
//! This module provides the MCP server struct and its tool methods; transport
//! startup lives in [`super::transport`].

use rmcp::{
    RoleServer, ServerHandler,
    handler::server::{router::tool::ToolRouter, tool::ToolCallContext, wrapper::Parameters},
    model::*,
    service::RequestContext,
    task_manager::{TaskExit, TaskManager, TaskOptions},
    tool, tool_handler, tool_router,
};

use crate::engine::CrawlEngineBuilder;
use crate::types::CrawlConfig;

use super::tool_result::{parse_format, structured_success, to_structured, validate_url};

/// Crawlberg MCP server.
///
/// Provides web scraping, crawling, and mapping capabilities via MCP tools.
///
/// The server holds a default `CrawlConfig` that is used as the base for
/// all tool calls. Per-request parameters override specific fields.
pub struct CrawlbergMcp {
    tool_router: ToolRouter<CrawlbergMcp>,
    /// SEP-2663 Tasks extension runtime. `Arc`-backed and cheaply cloneable;
    /// all clones share the same task store so a task created on one request
    /// remains observable via `tasks/get` on later (possibly stateless-HTTP)
    /// requests served by a different `CrawlbergMcp` instance.
    task_manager: TaskManager,
    /// Default crawl configuration
    config: CrawlConfig,
}

impl Clone for CrawlbergMcp {
    fn clone(&self) -> Self {
        Self {
            tool_router: self.tool_router.clone(),
            task_manager: self.task_manager.clone(),
            config: self.config.clone(),
        }
    }
}

#[tool_router]
impl CrawlbergMcp {
    /// Create a new Crawlberg MCP server instance with default config.
    pub fn new() -> Self {
        Self::with_config(CrawlConfig::default())
    }

    /// Create a new Crawlberg MCP server instance with explicit config.
    ///
    /// Each instance gets its own [`TaskManager`], which is correct for the
    /// single long-lived stdio server. HTTP callers that materialize a new
    /// instance per request should use [`Self::with_config_and_tasks`] to share
    /// one task store across instances.
    ///
    /// # Arguments
    ///
    /// * `config` - Default crawl configuration for all tool calls
    pub fn with_config(config: CrawlConfig) -> Self {
        Self::with_config_and_tasks(config, TaskManager::new())
    }

    /// Create a new Crawlberg MCP server instance sharing an existing
    /// [`TaskManager`].
    ///
    /// Use this when several instances must observe the same SEP-2663 task
    /// store — notably the stateless Streamable HTTP transport, which builds a
    /// fresh instance per request. Passing a shared, `Arc`-backed manager keeps
    /// a task created on the originating `tools/call` observable on the later
    /// `tasks/get` / `tasks/update` / `tasks/cancel` requests.
    pub fn with_config_and_tasks(config: CrawlConfig, task_manager: TaskManager) -> Self {
        Self {
            tool_router: Self::tool_router(),
            task_manager,
            config,
        }
    }

    // ~keep Build engines per request because each tool call can apply different crawl config overrides.

    /// Build a CrawlEngine from the stored config with parameter overrides applied.
    fn build_engine(&self, config: CrawlConfig) -> Result<crate::engine::CrawlEngine, rmcp::ErrorData> {
        CrawlEngineBuilder::new()
            .config(config)
            .build()
            .map_err(|e| rmcp::ErrorData::internal_error(format!("Failed to build engine: {e}"), None))
    }

    /// Scrape a single URL and extract content as markdown or JSON.
    ///
    /// Returns the page content, metadata, links, images, and feeds.
    /// Use `format: "json"` for structured output or `format: "markdown"` (default)
    /// for human-readable content.
    #[tool(
        description = "Scrape a single URL and extract content as markdown or JSON. Returns page content, metadata, links, and images.",
        output_schema = rmcp::handler::server::common::schema_for_output::<crate::types::ScrapeResult>(),
        annotations(
            title = "Scrape URL",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn scrape(
        &self,
        Parameters(params): Parameters<super::params::ScrapeParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        use super::errors::crawl_error_to_tool_result;
        use super::format::{format_as_json, format_as_markdown};

        validate_url(&params.url)?;

        let mut config = self.config.clone();
        if let Some(true) = params.only_main_content {
            config.content.preprocessing_preset = "aggressive".to_owned();
        }

        #[cfg(feature = "browser-chromiumoxide")]
        let config = {
            let mut config = config;
            if let Some(true) = params.use_browser {
                config.browser.mode = crate::types::BrowserMode::Always;
            }
            config
        };

        let engine = self.build_engine(config)?;
        let result = match engine.scrape(&params.url).await {
            Ok(result) => result,
            Err(error) => return crawl_error_to_tool_result(error),
        };

        let text = if parse_format(&params.format) == "json" {
            format_as_json(&result)
        } else {
            format_as_markdown(&result)
        };

        Ok(structured_success(to_structured(&result)?, text))
    }

    /// Crawl a website following links up to a configured depth.
    ///
    /// Starts from the given URL and follows links, returning content for all
    /// discovered pages. Use `stay_on_domain: true` to restrict to the same domain.
    #[tool(
        description = "Crawl a website following links. Returns content for all discovered pages up to max_depth/max_pages.",
        output_schema = rmcp::handler::server::common::schema_for_output::<crate::types::CrawlResult>(),
        annotations(title = "Crawl Website", read_only_hint = true, open_world_hint = true)
    )]
    async fn crawl(
        &self,
        Parameters(params): Parameters<super::params::CrawlParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        use super::errors::crawl_error_to_tool_result;
        use super::format::{format_crawl_as_json, format_crawl_as_markdown};

        validate_url(&params.url)?;

        if let Some(depth) = params.max_depth
            && depth > 100
        {
            return Err(rmcp::ErrorData::invalid_params("max_depth must be <= 100", None));
        }
        if let Some(pages) = params.max_pages
            && (pages == 0 || pages > 100_000)
        {
            return Err(rmcp::ErrorData::invalid_params("max_pages must be 1..=100000", None));
        }

        let mut config = self.config.clone();
        if let Some(depth) = params.max_depth {
            config.max_depth = Some(depth);
        }
        if let Some(pages) = params.max_pages {
            config.max_pages = Some(pages);
        }
        if let Some(stay) = params.stay_on_domain {
            config.stay_on_domain = stay;
        }
        if let Some(respect_robots_txt) = params.respect_robots_txt {
            config.respect_robots_txt = respect_robots_txt;
        }

        let engine = self.build_engine(config)?;
        let result = match engine.crawl(&params.url).await {
            Ok(result) => result,
            Err(error) => return crawl_error_to_tool_result(error),
        };

        let text = if parse_format(&params.format) == "json" {
            format_crawl_as_json(&result)
        } else {
            format_crawl_as_markdown(&result)
        };

        Ok(structured_success(to_structured(&result)?, text))
    }

    /// Discover all pages on a website via links and sitemaps.
    ///
    /// Returns a list of all discovered URLs with their metadata (last modified,
    /// change frequency, priority). Use `search` to filter URLs by substring.
    #[tool(
        description = "Discover all pages on a website via links and sitemaps. Returns a list of discovered URLs.",
        output_schema = rmcp::handler::server::common::schema_for_output::<crate::types::MapResult>(),
        annotations(
            title = "Map Website",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn map(
        &self,
        Parameters(params): Parameters<super::params::MapParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        use super::errors::crawl_error_to_tool_result;
        use super::format::format_map_result;

        validate_url(&params.url)?;

        let mut config = self.config.clone();
        if let Some(limit) = params.limit {
            config.map_limit = Some(limit);
        }
        if let Some(ref search) = params.search {
            config.map_search = Some(search.clone());
        }
        if let Some(robots) = params.respect_robots_txt {
            config.respect_robots_txt = robots;
        }

        let engine = self.build_engine(config)?;
        let result = match engine.map(&params.url).await {
            Ok(result) => result,
            Err(error) => return crawl_error_to_tool_result(error),
        };

        let text = format_map_result(&result);
        Ok(structured_success(to_structured(&result)?, text))
    }

    /// Scrape multiple URLs concurrently.
    ///
    /// Efficiently processes multiple URLs in parallel and returns combined results.
    #[tool(
        description = "Scrape multiple URLs concurrently. Returns results for all URLs.",
        output_schema = rmcp::handler::server::common::schema_for_output::<Vec<super::outputs::BatchScrapeItem>>(),
        annotations(title = "Batch Scrape", read_only_hint = true, open_world_hint = true)
    )]
    async fn batch_scrape(
        &self,
        Parameters(params): Parameters<super::params::BatchScrapeParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        use super::format::{format_as_json, format_as_markdown};

        if params.urls.is_empty() {
            return Err(rmcp::ErrorData::invalid_params("urls array must not be empty", None));
        }

        for url in &params.urls {
            validate_url(url)?;
        }

        let mut config = self.config.clone();
        if let Some(concurrency) = params.concurrency {
            config.max_concurrent = Some(concurrency);
        }

        let engine = self.build_engine(config)?;
        let url_refs: Vec<&str> = params.urls.iter().map(|s| s.as_str()).collect();
        let results = engine.batch_scrape(&url_refs).await;

        let is_json = parse_format(&params.format) == "json";

        let mut response = String::new();
        let mut items: Vec<super::outputs::BatchScrapeItem> = Vec::with_capacity(results.len());
        for (url, result) in &results {
            match result {
                Ok(scrape_result) => {
                    if is_json {
                        response.push_str(&format_as_json(scrape_result));
                    } else {
                        response.push_str(&format!("## {url}\n\n"));
                        response.push_str(&format_as_markdown(scrape_result));
                    }
                    response.push_str("\n\n---\n\n");
                    items.push(super::outputs::BatchScrapeItem {
                        url: url.to_string(),
                        ok: true,
                        result: Some(scrape_result.clone()),
                        error: None,
                    });
                }
                Err(e) => {
                    response.push_str(&format!("## {url}\n\n**Error:** {e}\n\n---\n\n"));
                    items.push(super::outputs::BatchScrapeItem {
                        url: url.to_string(),
                        ok: false,
                        result: None,
                        error: Some(e.to_string()),
                    });
                }
            }
        }

        Ok(structured_success(to_structured(&items)?, response))
    }

    /// Crawl multiple seed URLs concurrently.
    ///
    /// Efficiently crawls multiple websites in parallel and returns combined results.
    #[tool(
        description = "Crawl multiple seed URLs concurrently. Returns crawl results for all seeds.",
        output_schema = rmcp::handler::server::common::schema_for_output::<Vec<super::outputs::BatchCrawlItem>>(),
        annotations(title = "Batch Crawl", read_only_hint = true, open_world_hint = true)
    )]
    async fn batch_crawl(
        &self,
        Parameters(params): Parameters<super::params::BatchCrawlParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        use super::format::{format_crawl_as_json, format_crawl_as_markdown};

        if params.urls.is_empty() {
            return Err(rmcp::ErrorData::invalid_params("urls array must not be empty", None));
        }
        for url in &params.urls {
            validate_url(url)?;
        }
        if let Some(depth) = params.max_depth
            && depth > 100
        {
            return Err(rmcp::ErrorData::invalid_params("max_depth must be <= 100", None));
        }
        if let Some(pages) = params.max_pages
            && (pages == 0 || pages > 100_000)
        {
            return Err(rmcp::ErrorData::invalid_params("max_pages must be 1..=100000", None));
        }

        let mut config = self.config.clone();
        if let Some(depth) = params.max_depth {
            config.max_depth = Some(depth);
        }
        if let Some(pages) = params.max_pages {
            config.max_pages = Some(pages);
        }
        if let Some(stay) = params.stay_on_domain {
            config.stay_on_domain = stay;
        }
        if let Some(concurrency) = params.concurrency {
            config.max_concurrent = Some(concurrency);
        }

        let engine = self.build_engine(config)?;
        let url_refs: Vec<&str> = params.urls.iter().map(|s| s.as_str()).collect();
        let results = engine.batch_crawl(&url_refs).await;

        let is_json = parse_format(&params.format) == "json";

        let mut response = String::new();
        let mut items: Vec<super::outputs::BatchCrawlItem> = Vec::with_capacity(results.len());
        for (url, result) in &results {
            match result {
                Ok(crawl_result) => {
                    if is_json {
                        response.push_str(&format_crawl_as_json(crawl_result));
                    } else {
                        response.push_str(&format!("## {url}\n\n"));
                        response.push_str(&format_crawl_as_markdown(crawl_result));
                    }
                    response.push_str("\n\n---\n\n");
                    items.push(super::outputs::BatchCrawlItem {
                        url: url.to_string(),
                        ok: true,
                        result: Some(crawl_result.clone()),
                        error: None,
                    });
                }
                Err(e) => {
                    response.push_str(&format!("## {url}\n\n**Error:** {e}\n\n---\n\n"));
                    items.push(super::outputs::BatchCrawlItem {
                        url: url.to_string(),
                        ok: false,
                        result: None,
                        error: Some(e.to_string()),
                    });
                }
            }
        }

        Ok(structured_success(to_structured(&items)?, response))
    }

    /// Download a document from a URL.
    ///
    /// Downloads the raw document bytes and returns metadata about the downloaded file
    /// including its MIME type, size, and content hash.
    #[tool(
        description = "Download a document from a URL. Returns metadata about the downloaded file.",
        output_schema = rmcp::handler::server::common::schema_for_output::<super::outputs::DownloadOutput>(),
        annotations(title = "Download Document", read_only_hint = true, open_world_hint = true)
    )]
    async fn download(
        &self,
        Parameters(params): Parameters<super::params::DownloadParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        use super::errors::crawl_error_to_tool_result;

        validate_url(&params.url)?;

        let mut config = self.config.clone();
        config.download_documents = true;
        if let Some(max_size) = params.max_size {
            config.document_max_size = Some(max_size);
        }

        let engine = self.build_engine(config)?;
        let result = match engine.scrape(&params.url).await {
            Ok(result) => result,
            Err(error) => return crawl_error_to_tool_result(error),
        };

        let output = if let Some(ref doc) = result.downloaded_document {
            super::outputs::DownloadOutput {
                url: doc.url.clone(),
                mime_type: Some(doc.mime_type.clone().into_owned()),
                size: Some(doc.size),
                filename: doc.filename.as_ref().map(|filename| filename.to_string()),
                content_hash: Some(doc.content_hash.to_string()),
                ..Default::default()
            }
        } else {
            super::outputs::DownloadOutput {
                url: crate::net::userinfo::parse(&params.url).map_or_else(|| result.final_url.clone(), String::from),
                content_type: Some(result.content_type.clone()),
                status_code: Some(result.status_code),
                body_size: Some(result.body_size),
                note: Some("URL returned HTML content, not a downloadable document".to_string()),
                ..Default::default()
            }
        };

        let structured = to_structured(&output)?;
        let text = serde_json::to_string_pretty(&structured).unwrap_or_else(|_| structured.to_string());
        Ok(structured_success(structured, text))
    }

    /// Execute browser actions on a page.
    #[tool(
        description = "Execute browser actions on a page. Actions may mutate page or application state.",
        output_schema = rmcp::handler::server::common::schema_for_output::<crate::types::InteractionResult>(),
        annotations(
            title = "Interact",
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn interact(
        &self,
        Parameters(params): Parameters<super::params::InteractParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        use super::errors::crawl_error_to_tool_result;

        validate_url(&params.url)?;
        let actions = params
            .actions
            .into_iter()
            .map(serde_json::from_value)
            .collect::<Result<Vec<crate::PageAction>, _>>()
            .map_err(|e| rmcp::ErrorData::invalid_params(format!("invalid action payload: {e}"), None))?;

        let engine = self.build_engine(self.config.clone())?;
        let result = match engine.interact(&params.url, &actions).await {
            Ok(result) => result,
            Err(error) => return crawl_error_to_tool_result(error),
        };
        let structured = to_structured(&result)?;
        let text = serde_json::to_string_pretty(&structured).unwrap_or_else(|_| structured.to_string());

        Ok(structured_success(structured, text))
    }

    /// Convert markdown links into numbered citations.
    ///
    /// Rewrites inline `[text](url)` links to `text[N]` markers and appends a
    /// numbered reference list. Useful for producing LLM-friendly citations from
    /// scraped markdown.
    #[tool(
        description = "Convert markdown links into numbered citations with an appended reference list.",
        output_schema = rmcp::handler::server::common::schema_for_output::<crate::citations::CitationResult>(),
        annotations(
            title = "Generate Citations",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn generate_citations(
        &self,
        Parameters(params): Parameters<super::params::GenerateCitationsParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let result = crate::citations::generate_citations(&params.markdown);
        let structured = to_structured(&result)?;
        let text = serde_json::to_string_pretty(&structured).unwrap_or_else(|_| structured.to_string());
        Ok(structured_success(structured, text))
    }

    /// Get the current crawlberg version.
    #[tool(
        description = "Get the current crawlberg library version.",
        output_schema = rmcp::handler::server::common::schema_for_output::<super::outputs::VersionOutput>(),
        annotations(
            title = "Get Version",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn get_version(
        &self,
        Parameters(_): Parameters<super::params::EmptyParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let output = super::outputs::VersionOutput {
            version: env!("CARGO_PKG_VERSION").to_string(),
        };

        let structured = to_structured(&output)?;
        let text = serde_json::to_string_pretty(&structured).unwrap_or_else(|_| structured.to_string());
        Ok(structured_success(structured, text))
    }
}

/// Read the SEP-2663 task augmentation from a request's `_meta`.
///
/// The service layer moves a request's `_meta` into
/// [`RequestContext::meta`](rmcp::service::RequestContext), so the augmentation
/// is read from there rather than from the (now-empty) request params.
///
/// Returns `Some(ttl_ms)` when the client asked for task-based execution (the
/// `io.modelcontextprotocol/tasks` extension key is present); the inner value
/// is the client-requested TTL in milliseconds, or `None` for "unspecified"
/// (the manager default applies). Returns `None` when no task was requested.
fn requested_task_ttl(meta: &rmcp::model::RequestMetaObject) -> Option<Option<u64>> {
    let augmentation = meta.get(rmcp::model::TASKS_EXTENSION_ID)?;
    let ttl_ms = augmentation.get("ttl").and_then(serde_json::Value::as_u64);
    Some(ttl_ms)
}

#[tool_handler]
impl ServerHandler for CrawlbergMcp {
    /// Dispatch a `tools/call`, honoring SEP-2663 task augmentation.
    ///
    /// When the client both declares the tasks capability and augments this
    /// request with the tasks extension, the tool runs as a background task and
    /// we return a task handle immediately; the client then polls `tasks/get`.
    /// Otherwise the tool runs inline and returns its result directly (the
    /// behavior the `#[tool_handler]`-generated `call_tool` would provide).
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        request_context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        let client_supports_tasks = request_context
            .client_capabilities()
            .is_some_and(|capabilities| capabilities.supports_tasks());
        let task_ttl = requested_task_ttl(&request_context.meta);

        // Run inline unless the client both supports and requested a task.
        let Some(ttl_ms) = task_ttl.filter(|_| client_supports_tasks) else {
            let context = ToolCallContext::new(self, request, request_context);
            return self.tool_router.call(context).await;
        };

        let options = match ttl_ms {
            Some(ttl_ms) => TaskOptions::new().with_ttl_ms(ttl_ms),
            None => TaskOptions::new(),
        };
        // Own a clone so the spawned operation is `'static`: the tool router is
        // driven against the moved `server`, borrowed only within the future.
        let server = self.clone();
        let task = self.task_manager.spawn(options, move |_task_context| {
            Box::pin(async move {
                let context = ToolCallContext::new(&server, request, request_context);
                match server.tool_router.call(context).await {
                    Ok(CallToolResponse::Complete(result)) => Ok(result),
                    Ok(_) => Err(TaskExit::Error(rmcp::ErrorData::internal_error(
                        "tool produced a non-final response inside a task",
                        None,
                    ))),
                    Err(error) => Err(TaskExit::Error(error)),
                }
            })
        });
        Ok(CallToolResponse::Task(CreateTaskResult::new(task)))
    }

    /// SEP-2663 `tasks/get`: report a task's current state.
    async fn get_task(
        &self,
        request: GetTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetTaskResult, rmcp::ErrorData> {
        self.task_manager.get_task(&request.task_id).map(GetTaskResult::new)
    }

    /// SEP-2663 `tasks/update`: deliver client responses to in-task input requests.
    async fn update_task(
        &self,
        request: UpdateTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), rmcp::ErrorData> {
        self.task_manager.update_task(&request.task_id, request.input_responses)
    }

    /// SEP-2663 `tasks/cancel`: request cooperative cancellation of a task.
    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), rmcp::ErrorData> {
        self.task_manager.cancel_task(&request.task_id)
    }

    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder().enable_tools().enable_tasks().build();

        let server_info = Implementation::new("crawlberg-mcp", env!("CARGO_PKG_VERSION"))
            .with_title("Crawlberg Web Crawling MCP Server")
            .with_description(
                "Web crawling and scraping library for extracting content from websites. \
                 Supports single-page scraping, multi-page crawling, site mapping, and batch operations.",
            )
            .with_website_url("https://github.com/xberg-io/crawlberg");

        InitializeResult::new(capabilities)
            .with_server_info(server_info)
            .with_instructions(
                "Scrape, crawl, and map websites. Use 'scrape' for single pages, 'crawl' for \
                 following links across a site, 'map' for discovering all URLs, and 'batch_scrape'/\
                 'batch_crawl' for processing multiple URLs concurrently. Use format: 'json' for \
                 structured output or 'markdown' (default) for human-readable content.",
            )
    }
}

impl Default for CrawlbergMcp {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// (name, read_only_hint, destructive_hint, open_world_hint) per tool.
    type ToolHintExpectation = (&'static str, Option<bool>, Option<bool>, Option<bool>);

    /// The server must advertise both the tools capability and the SEP-2663
    /// tasks extension so clients know they may request task-based execution.
    #[test]
    fn get_info_advertises_tools_and_tasks_capabilities() {
        let capabilities = CrawlbergMcp::new().get_info().capabilities;
        assert!(capabilities.tools.is_some(), "tools capability must be advertised");
        assert!(
            capabilities.supports_tasks(),
            "SEP-2663 tasks extension capability must be advertised"
        );
    }

    /// The SEP-2663 task augmentation is read from the request `_meta`: present
    /// key means "run as task" (with an optional TTL), absent means inline.
    #[test]
    fn requested_task_ttl_reads_augmentation_from_meta() {
        use rmcp::model::RequestMetaObject;

        let empty = RequestMetaObject::new();
        assert_eq!(
            requested_task_ttl(&empty),
            None,
            "no augmentation means inline execution"
        );

        let mut with_ttl = RequestMetaObject::new();
        with_ttl.insert(
            rmcp::model::TASKS_EXTENSION_ID.to_string(),
            serde_json::json!({ "ttl": 30_000 }),
        );
        assert_eq!(
            requested_task_ttl(&with_ttl),
            Some(Some(30_000)),
            "tasks extension key with ttl requests a task with that TTL"
        );

        let mut without_ttl = RequestMetaObject::new();
        without_ttl.insert(rmcp::model::TASKS_EXTENSION_ID.to_string(), serde_json::json!({}));
        assert_eq!(
            requested_task_ttl(&without_ttl),
            Some(None),
            "tasks extension key without ttl requests a task with default TTL"
        );
    }

    /// SEP-2106: every tool must advertise an `outputSchema` so schema-aware
    /// clients get typed results.
    #[test]
    fn every_tool_advertises_an_output_schema() {
        let tools = CrawlbergMcp::new().tool_router.list_all();
        for tool in &tools {
            assert!(
                tool.output_schema.is_some(),
                "tool `{}` must advertise an outputSchema (SEP-2106)",
                tool.name
            );
        }
    }

    /// An MCP caller cannot choose an `include_paths`/`exclude_paths` pattern: no tool declares
    /// one, and the tool parameters refuse unknown fields. A look-around pattern reaches an MCP
    /// crawl only from the server's own config.
    #[test]
    fn no_tool_accepts_a_path_pattern_from_the_caller() {
        let tools = CrawlbergMcp::new().tool_router.list_all();
        for tool in &tools {
            let properties = tool.input_schema.get("properties").and_then(|p| p.as_object());
            for key in properties.into_iter().flat_map(|p| p.keys()) {
                assert!(
                    !key.to_ascii_lowercase().contains("path") && !key.to_ascii_lowercase().contains("pattern"),
                    "tool `{}` must not take a path pattern from the caller, found `{key}`",
                    tool.name
                );
            }
        }
        for field in ["include_paths", "exclude_paths", "includePaths", "excludePaths"] {
            let args = serde_json::json!({ "url": "https://example.com", field: ["^/(?!private/)"] });
            assert!(
                serde_json::from_value::<crate::mcp::params::CrawlParams>(args.clone()).is_err(),
                "crawl must refuse {field}"
            );
            assert!(
                serde_json::from_value::<crate::mcp::params::MapParams>(args).is_err(),
                "map must refuse {field}"
            );
        }
    }

    /// The advertised `outputSchema` for each tool must not drift from the
    /// `structuredContent` the tool actually emits: every serialized field must
    /// be a declared schema property, and every required property must appear in
    /// the serialized output. Because both the schema and the structured content
    /// derive from the same types (schemars + serde), this catches any rename or
    /// skip mismatch between the two derivations.
    #[test]
    fn output_schemas_do_not_drift_from_structured_content() {
        let tools = CrawlbergMcp::new().tool_router.list_all();

        for (name, sample) in object_output_samples() {
            assert_serialized_matches_schema(name, &output_schema_of(&tools, name), &sample);
        }

        for (name, sample) in [
            ("batch_scrape", batch_scrape_sample()),
            ("batch_crawl", batch_crawl_sample()),
        ] {
            let item_schema = resolve_item_schema(&output_schema_of(&tools, name));
            for element in sample.as_array().expect("batch output sample must be an array") {
                assert_serialized_matches_schema(name, &item_schema, element);
            }
        }
    }

    /// One serialized `structuredContent` sample per object-returning tool.
    fn object_output_samples() -> Vec<(&'static str, serde_json::Value)> {
        vec![
            (
                "scrape",
                serde_json::to_value(crate::types::ScrapeResult::default()).unwrap(),
            ),
            (
                "crawl",
                serde_json::to_value(crate::types::CrawlResult::default()).unwrap(),
            ),
            ("map", serde_json::to_value(crate::types::MapResult::default()).unwrap()),
            (
                "interact",
                serde_json::to_value(crate::types::InteractionResult::default()).unwrap(),
            ),
            (
                "generate_citations",
                serde_json::to_value(crate::citations::CitationResult {
                    content: "text[1]".to_string(),
                    references: vec![crate::citations::CitationReference {
                        index: 1,
                        url: "https://example.com".to_string(),
                        text: "example".to_string(),
                    }],
                })
                .unwrap(),
            ),
            (
                "get_version",
                serde_json::to_value(crate::mcp::outputs::VersionOutput {
                    version: "1.0.0".to_string(),
                })
                .unwrap(),
            ),
            (
                "download",
                serde_json::to_value(crate::mcp::outputs::DownloadOutput {
                    url: "https://example.com/doc.pdf".to_string(),
                    mime_type: Some("application/pdf".to_string()),
                    size: Some(1024),
                    filename: Some("doc.pdf".to_string()),
                    content_hash: Some("abc123".to_string()),
                    content_type: Some("text/html".to_string()),
                    status_code: Some(200),
                    body_size: Some(2048),
                    note: Some("note".to_string()),
                })
                .unwrap(),
            ),
        ]
    }

    /// Serialized `structuredContent` for `batch_scrape`: one success, one failure.
    fn batch_scrape_sample() -> serde_json::Value {
        serde_json::to_value(vec![
            crate::mcp::outputs::BatchScrapeItem {
                url: "https://a.com".to_string(),
                ok: true,
                result: Some(crate::types::ScrapeResult::default()),
                error: None,
            },
            crate::mcp::outputs::BatchScrapeItem {
                url: "https://b.com".to_string(),
                ok: false,
                result: None,
                error: Some("boom".to_string()),
            },
        ])
        .unwrap()
    }

    /// Serialized `structuredContent` for `batch_crawl`: one success, one failure.
    fn batch_crawl_sample() -> serde_json::Value {
        serde_json::to_value(vec![
            crate::mcp::outputs::BatchCrawlItem {
                url: "https://a.com".to_string(),
                ok: true,
                result: Some(crate::types::CrawlResult::default()),
                error: None,
            },
            crate::mcp::outputs::BatchCrawlItem {
                url: "https://b.com".to_string(),
                ok: false,
                result: None,
                error: Some("boom".to_string()),
            },
        ])
        .unwrap()
    }

    /// The advertised `outputSchema` JSON object for a tool by name.
    fn output_schema_of(tools: &[Tool], name: &str) -> serde_json::Map<String, serde_json::Value> {
        let tool = tools
            .iter()
            .find(|tool| tool.name.as_ref() == name)
            .unwrap_or_else(|| panic!("tool `{name}` missing from router"));
        let schema = tool
            .output_schema
            .as_ref()
            .unwrap_or_else(|| panic!("tool `{name}` advertises no outputSchema"));
        (**schema).clone()
    }

    /// Resolve the element schema of an array-typed `outputSchema`, following a
    /// top-level `items` `$ref` into `$defs`.
    fn resolve_item_schema(
        array_schema: &serde_json::Map<String, serde_json::Value>,
    ) -> serde_json::Map<String, serde_json::Value> {
        let items = array_schema
            .get("items")
            .expect("array outputSchema must declare `items`");
        if let Some(reference) = items.get("$ref").and_then(serde_json::Value::as_str) {
            let name = reference
                .strip_prefix("#/$defs/")
                .unwrap_or_else(|| panic!("unexpected $ref form: {reference}"));
            array_schema
                .get("$defs")
                .and_then(|defs| defs.get(name))
                .and_then(serde_json::Value::as_object)
                .cloned()
                .unwrap_or_else(|| panic!("$defs is missing `{name}`"))
        } else {
            items
                .as_object()
                .cloned()
                .unwrap_or_else(|| panic!("array `items` is neither a $ref nor an inline object schema"))
        }
    }

    /// Assert a serialized object conforms to an object schema: no undeclared
    /// fields, and all required properties present.
    fn assert_serialized_matches_schema(
        name: &str,
        object_schema: &serde_json::Map<String, serde_json::Value>,
        sample: &serde_json::Value,
    ) {
        let properties: std::collections::BTreeSet<&str> = object_schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
            .map(|props| props.keys().map(String::as_str).collect())
            .unwrap_or_default();
        let object = sample
            .as_object()
            .unwrap_or_else(|| panic!("tool `{name}`: sample structuredContent is not a JSON object"));

        for key in object.keys() {
            assert!(
                properties.contains(key.as_str()),
                "tool `{name}`: serialized field `{key}` is not declared in outputSchema.properties (schema/output drift)"
            );
        }
        if let Some(required) = object_schema.get("required").and_then(serde_json::Value::as_array) {
            for req in required.iter().filter_map(serde_json::Value::as_str) {
                assert!(
                    object.contains_key(req),
                    "tool `{name}`: outputSchema requires `{req}` but it is absent from serialized output (drift)"
                );
            }
        }
    }

    /// Every tool must advertise rmcp annotation hints so MCP clients can reason
    /// about safety: `open_world_hint` for web-touching tools, `destructive_hint`
    /// for the one tool that mutates remote state.
    #[test]
    fn all_tools_declare_expected_annotation_hints() {
        let tools = CrawlbergMcp::new().tool_router.list_all();
        let by_name: HashMap<&str, &Tool> = tools.iter().map(|t| (t.name.as_ref(), t)).collect();

        let expected: &[ToolHintExpectation] = &[
            ("scrape", Some(true), None, Some(true)),
            ("crawl", Some(true), None, Some(true)),
            ("map", Some(true), None, Some(true)),
            ("batch_scrape", Some(true), None, Some(true)),
            ("batch_crawl", Some(true), None, Some(true)),
            ("download", Some(true), None, Some(true)),
            ("interact", Some(false), Some(true), Some(true)),
            ("generate_citations", Some(true), None, Some(false)),
            ("get_version", Some(true), None, Some(false)),
        ];

        assert_eq!(
            tools.len(),
            expected.len(),
            "tool count drifted from annotation expectations"
        );

        for (name, read_only, destructive, open_world) in expected {
            let tool = by_name
                .get(name)
                .unwrap_or_else(|| panic!("tool `{name}` missing from router"));
            let ann = tool
                .annotations
                .as_ref()
                .unwrap_or_else(|| panic!("tool `{name}` has no annotations"));
            assert_eq!(ann.read_only_hint, *read_only, "read_only_hint mismatch for `{name}`");
            assert_eq!(
                ann.destructive_hint, *destructive,
                "destructive_hint mismatch for `{name}`"
            );
            assert_eq!(
                ann.open_world_hint, *open_world,
                "open_world_hint mismatch for `{name}`"
            );
            assert!(ann.title.is_some(), "tool `{name}` is missing a title annotation");
        }
    }

    #[tokio::test]
    async fn download_of_an_html_page_reports_the_url_without_its_password() {
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_raw("<html><body>page</body></html>", "text/html"),
            )
            .mount(&mock)
            .await;
        let server = CrawlbergMcp::with_config(CrawlConfig::builder().allow_private_networks(true).build());
        let url = format!("{}/doc", mock.uri().replacen("http://", "http://user:MCP-PW-55@", 1));

        let result = server
            .download(Parameters(super::super::params::DownloadParams { url, max_size: None }))
            .await
            .expect("the tool call must succeed");

        let output = result.structured_content.expect("the output is structured");
        assert_eq!(
            output["url"],
            format!("{}/doc", mock.uri()),
            "the HTML branch reports the URL without its userinfo: {output}"
        );
        assert!(
            !output.to_string().contains("MCP-PW-55"),
            "the output must not carry the password: {output}"
        );
    }

    #[tokio::test]
    async fn map_of_a_seed_robots_txt_disallows_is_a_forbidden_tool_error() {
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/robots.txt"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_raw("User-agent: *\nDisallow: /private\n", "text/plain"),
            )
            .mount(&mock)
            .await;
        let server = CrawlbergMcp::with_config(CrawlConfig::builder().allow_private_networks(true).build());

        let result = server
            .map(Parameters(super::super::params::MapParams {
                url: format!("{}/private", mock.uri()),
                limit: None,
                search: None,
                respect_robots_txt: Some(true),
            }))
            .await
            .expect("a refusal is a tool error, not a protocol error");

        assert_eq!(result.is_error, Some(true), "the refusal must be a tool error");
        let text = result
            .content
            .iter()
            .find_map(|block| block.as_text().map(|content| content.text.clone()))
            .unwrap_or_default();
        assert_eq!(text, "forbidden: robots.txt disallows /private");
    }

    #[tokio::test]
    async fn crawl_can_override_the_server_robots_policy_without_fetching_robots() {
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/robots.txt"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_raw("User-agent: *\nDisallow: /private\n", "text/plain"),
            )
            .mount(&mock)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/private"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_raw("<html><body>page</body></html>", "text/html"),
            )
            .mount(&mock)
            .await;
        let config = CrawlConfig {
            respect_robots_txt: true,
            ..CrawlConfig::builder().allow_private_networks(true).max_depth(0).build()
        };
        let server = CrawlbergMcp::with_config(config);

        let refused = server
            .crawl(Parameters(super::super::params::CrawlParams {
                url: format!("{}/private", mock.uri()),
                max_depth: None,
                max_pages: None,
                format: None,
                stay_on_domain: None,
                respect_robots_txt: None,
            }))
            .await
            .expect("robots refusal is returned as a structured crawl result");
        assert_eq!(refused.is_error, Some(false));
        let refused_result = refused.structured_content.as_ref().expect("structured crawl result");
        assert_eq!(refused_result["was_skipped"], true);
        assert_eq!(refused_result["error"], "robots.txt disallows /private");

        let allowed = server
            .crawl(Parameters(super::super::params::CrawlParams {
                url: format!("{}/private", mock.uri()),
                max_depth: None,
                max_pages: None,
                format: None,
                stay_on_domain: None,
                respect_robots_txt: Some(false),
            }))
            .await
            .expect("the robots override permits the crawl");

        assert_eq!(allowed.is_error, Some(false));
        let allowed_result = allowed.structured_content.as_ref().expect("structured crawl result");
        assert_eq!(allowed_result["was_skipped"], false);
        assert_eq!(allowed_result["error"], serde_json::Value::Null);
        let requests = mock.received_requests().await.expect("wiremock records requests");
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.url.path() == "/robots.txt")
                .count(),
            1,
            "only the control crawl may request robots.txt"
        );
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.url.path() == "/private")
                .count(),
            1,
            "only the robots-disabled crawl may fetch the disallowed page"
        );
    }
}
