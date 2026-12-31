use std::future::Future;
use std::io;

use futures::SinkExt;
use futures::channel::mpsc::{Sender, channel, unbounded};
use futures::channel::oneshot::channel as oneshot_channel;
use futures::select;

use async_tungstenite::tungstenite::http::HeaderMap;
use chromiumoxide_cdp::cdp::browser_protocol::browser::{
    BrowserContextId, CloseReturns, GetVersionParams, GetVersionReturns,
};
use chromiumoxide_cdp::cdp::browser_protocol::network::{Cookie, CookieParam};
use chromiumoxide_cdp::cdp::browser_protocol::storage::{ClearCookiesParams, GetCookiesParams, SetCookiesParams};
use chromiumoxide_cdp::cdp::browser_protocol::target::{
    CreateBrowserContextParams, CreateTargetParams, DisposeBrowserContextParams, TargetId, TargetInfo,
};
use chromiumoxide_cdp::cdp::{CdpEventMessage, IntoEventKind};
use chromiumoxide_types::*;

pub use self::config::{BrowserConfig, BrowserConfigBuilder, LAUNCH_TIMEOUT};
use crate::async_process::{Child, ExitStatus, ManagedChild, SpawnedChild};
use crate::cmd::{CommandMessage, to_command_response};
use crate::conn::{CdpSocket, ConnectHeaders, Connection};
use crate::error::{BrowserStderr, CdpError, Result};
use crate::handler::browser::BrowserContext;
use crate::handler::{Handler, HandlerConfig, HandlerConnection, HandlerMessage};
use crate::listeners::{EventListenerRequest, EventStream};
use crate::page::Page;
use crate::utils;

mod argument;
mod config;
#[cfg(unix)]
mod pipe;
mod tls;

/// A [`Browser`] is created when chromiumoxide connects to a Chromium instance.
#[derive(Debug)]
pub struct Browser {
    owned_termination: std::sync::Arc<crate::handler::termination::OwnedTermination>,
    /// The `Sender` to send messages to the connection handler that drives the
    /// websocket
    sender: Sender<HandlerMessage>,
    /// How the spawned chromium instance was configured, if any
    config: Option<BrowserConfig>,
    /// The spawned chromium instance
    child: Option<SpawnedChild>,
    /// The debug web socket url of the chromium instance
    debug_ws_url: String,
    /// The headers of the handshake with a browser that the caller connected to.
    connect_headers: ConnectHeaders,
    /// The context of the browser
    browser_context: BrowserContext,
    #[cfg(unix)]
    pipe_hub: Option<crate::pipe::PipeHub>,
}

struct LaunchConnection {
    address: String,
    connection: HandlerConnection,
    #[cfg(unix)]
    hub: Option<crate::pipe::PipeHub>,
}

/// Browser connection information.
#[derive(serde::Deserialize, Debug, Default)]
pub struct BrowserConnection {
    #[serde(rename = "Browser")]
    /// The browser name
    pub browser: String,
    #[serde(rename = "Protocol-Version")]
    /// Browser version
    pub protocol_version: String,
    #[serde(rename = "User-Agent")]
    /// User Agent used by default.
    pub user_agent: String,
    #[serde(rename = "V8-Version")]
    /// The v8 engine version
    pub v8_version: String,
    #[serde(rename = "WebKit-Version")]
    /// Webkit version
    pub webkit_version: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    /// Remote debugging address
    pub web_socket_debugger_url: String,
}

impl Browser {
    /// Declare termination only for a process owned by this browser in this process. ~keep
    pub fn begin_owned_termination(&self) -> bool {
        if !self.has_owned_process() || self.spawned_elsewhere() {
            return false;
        }
        self.owned_termination.request();
        true
    }

    /// Whether a terminal transport close was observed after this process requested owned teardown. ~keep
    pub fn observed_owned_termination(&self) -> bool {
        self.owned_termination.observed()
    }

    /// Classify a matching connection's EOF/Close (`None`) or typed terminal error after owned intent. ~keep
    /// A borrowed browser, a forked copy, and a nonterminal error never establish expected teardown. ~keep
    pub fn observe_owned_transport_end(&self, error: Option<&crate::error::CdpError>) -> bool {
        self.owned_termination.observe(error)
    }

    /// Connect to an already running chromium instance via the given URL.
    ///
    /// If the URL is a http(s) URL, it will first attempt to retrieve the Websocket URL from the `json/version` endpoint.
    /// On Android an https URL is refused and that lookup follows no redirect.
    pub async fn connect(url: impl Into<String>) -> Result<(Self, Handler)> {
        Self::connect_with_config(url, HandlerConfig::default()).await
    }

    // Connect to an already running chromium instance with a given `HandlerConfig`.
    ///
    /// If the URL is a http URL, it will first attempt to retrieve the Websocket URL from the `json/version` endpoint.
    pub async fn connect_with_config(url: impl Into<String>, config: HandlerConfig) -> Result<(Self, Handler)> {
        Self::connect_with_headers(url, config, HeaderMap::new()).await
    }

    /// Like [`Self::connect_with_config`], with `headers` added to the WebSocket handshake, for
    /// example an `Authorization` header that the browser's server requires. The returned browser
    /// keeps them for [`Self::open_websocket`].
    ///
    /// With headers, `url` must be a `ws://` or `wss://` address. An `http://` address is refused,
    /// because its `json/version` lookup names another address, possibly on another host. The
    /// handshake does not follow a redirect. A `wss` certificate is checked by the platform's
    /// verifier.
    pub async fn connect_with_headers(
        url: impl Into<String>,
        config: HandlerConfig,
        headers: HeaderMap,
    ) -> Result<(Self, Handler)> {
        let mut debug_ws_url = url.into();
        let headers = ConnectHeaders::new(headers);

        if debug_ws_url.starts_with("http") {
            if !headers.is_empty() {
                return Err(CdpError::msg(
                    "connection headers can be sent only to a ws:// or wss:// address",
                ));
            }
            match tls::discovery_client(&debug_ws_url, cfg!(target_os = "android"))?
                .get(
                    if debug_ws_url.ends_with("/json/version") || debug_ws_url.ends_with("/json/version/") {
                        debug_ws_url.clone()
                    } else {
                        format!(
                            "{}{}json/version",
                            &debug_ws_url,
                            if debug_ws_url.ends_with('/') { "" } else { "/" }
                        )
                    },
                )
                .header("content-type", "application/json")
                .send()
                .await
            {
                Ok(req) => {
                    let socketaddr = req.remote_addr().unwrap();
                    let connection: BrowserConnection =
                        serde_json::from_slice(&req.bytes().await.unwrap_or_default()).unwrap_or_default();

                    if !connection.web_socket_debugger_url.is_empty() {
                        // prevent proxy interfaces from returning local ips to connect to the exact machine
                        debug_ws_url = connection
                            .web_socket_debugger_url
                            .replace("127.0.0.1", &socketaddr.ip().to_string());
                    }
                }
                Err(_) => return Err(CdpError::NoResponse),
            }
        }

        let conn = Connection::<CdpEventMessage>::connect_with_headers(&debug_ws_url, &headers).await?;

        let (tx, rx) = channel(1);

        let fut = Handler::new(conn, rx, config);
        let browser_context = fut.default_browser_context().clone();

        let browser = Self {
            owned_termination: std::sync::Arc::clone(&fut.owned_termination),
            sender: tx,
            config: None,
            child: None,
            debug_ws_url,
            connect_headers: headers,
            #[cfg(unix)]
            pipe_hub: None,
            browser_context,
        };
        Ok((browser, fut))
    }

    /// Launches a new instance of `chromium` in the background and attaches to
    /// its debug web socket.
    ///
    /// This fails when no chromium executable could be detected.
    ///
    /// This fails if no web socket url could be detected from the child
    /// processes stderr for more than the configured `launch_timeout`
    /// (20 seconds by default).
    pub async fn launch(config: BrowserConfig) -> Result<(Self, Handler)> {
        Self::launch_with(config, BrowserConfig::launch).await
    }

    /// Like [`Self::launch`], with the child process started by `spawn`.
    ///
    /// `spawn` gets the final config and runs once, before the wait for the web socket url. A
    /// caller that must know the process from the moment it exists records it there.
    pub async fn launch_with(
        config: BrowserConfig,
        spawn: impl FnOnce(&BrowserConfig) -> io::Result<Child>,
    ) -> Result<(Self, Handler)> {
        Self::launch_process(config, |config| spawn(config).map(SpawnedChild::Runtime)).await
    }

    /// Launch with native Unix child waits, avoiding process-wide SIGCHLD registration.
    /// Managed instances expose their child through [`Self::get_mut_managed_child`].
    pub async fn launch_managed(config: BrowserConfig) -> Result<(Self, Handler)> {
        Self::launch_managed_with(config, BrowserConfig::launch_managed).await
    }

    /// Like [`Self::launch_managed`], with the managed process recorded by the caller at spawn.
    pub async fn launch_managed_with(
        config: BrowserConfig,
        spawn: impl FnOnce(&BrowserConfig) -> io::Result<ManagedChild>,
    ) -> Result<(Self, Handler)> {
        #[cfg(unix)]
        {
            Self::launch_process(config, |config| spawn(config).map(SpawnedChild::Managed)).await
        }
        #[cfg(not(unix))]
        Self::launch_with(config, spawn).await
    }

    async fn launch_process(
        mut config: BrowserConfig,
        spawn: impl FnOnce(&BrowserConfig) -> io::Result<SpawnedChild>,
    ) -> Result<(Self, Handler)> {
        // Canonalize paths to reduce issues with sandboxing
        config.executable = utils::canonicalize_except_snap(config.executable).await?;

        // Launch a new chromium instance
        let mut child = spawn(&config)?;
        // A child that `BrowserConfig::command` started on a private debugging pipe holds this
        // end of it. A child with none printed a web socket url on its stderr.
        #[cfg(unix)]
        let pipe = child.take_debugging_pipe();

        /// Faillible initialization to run once the child process is created.
        ///
        /// All faillible calls must be executed inside this function. This ensures that all
        /// errors are caught and that the child process is properly cleaned-up.
        async fn with_child(
            config: &BrowserConfig,
            child: &mut SpawnedChild,
            #[cfg(unix)] pipe: Option<std::os::unix::net::UnixStream>,
        ) -> Result<LaunchConnection> {
            #[cfg(unix)]
            if let Some(pipe) = pipe {
                return self::pipe::initialize(pipe, child, config.launch_timeout).await;
            }
            let dur = config.launch_timeout;
            let timeout_fut = Box::pin(tokio::time::sleep(dur));

            // extract the ws:
            let debug_ws_url = ws_url_from_output(child, timeout_fut).await?;
            let conn = Connection::<CdpEventMessage>::connect(&debug_ws_url).await?;
            Ok(LaunchConnection {
                address: debug_ws_url,
                connection: HandlerConnection::WebSocket(conn),
                #[cfg(unix)]
                hub: None,
            })
        }

        let launch = match with_child(
            &config,
            &mut child,
            #[cfg(unix)]
            pipe,
        )
        .await
        {
            Ok(conn) => conn,
            Err(e) => {
                // An initialization error occurred, clean up the process
                if let Ok(Some(_)) = child.try_wait() {
                    // already exited, do nothing, may happen if the browser crashed
                } else {
                    // the process is still alive, kill it and wait for exit (avoid zombie processes)
                    child
                        .kill()
                        .await
                        .expect("`Browser::launch` failed but could not clean-up the child process (`kill`)");
                    child
                        .wait()
                        .await
                        .expect("`Browser::launch` failed but could not clean-up the child process (`wait`)");
                }
                return Err(e);
            }
        };

        // Only infaillible calls are allowed after this point to avoid clean-up issues with the
        // child process.

        let (tx, rx) = channel(1);

        let handler_config = HandlerConfig {
            ignore_https_errors: config.ignore_https_errors,
            ignore_invalid_messages: config.ignore_invalid_messages,
            viewport: config.viewport.clone(),
            context_ids: Vec::new(),
            request_timeout: config.request_timeout,
            request_intercept: config.request_intercept,
            cache_enabled: config.cache_enabled,
            manage_child_targets: config.manage_child_targets,
        };

        let fut = Handler::with_connection(launch.connection, rx, handler_config);
        let browser_context = fut.default_browser_context().clone();

        let browser = Self {
            owned_termination: std::sync::Arc::clone(&fut.owned_termination),
            sender: tx,
            config: Some(config),
            child: Some(child),
            debug_ws_url: launch.address,
            connect_headers: ConnectHeaders::default(),
            #[cfg(unix)]
            pipe_hub: launch.hub,
            browser_context,
        };

        Ok((browser, fut))
    }

    /// Request to fetch all existing browser targets.
    ///
    /// By default, only targets launched after the browser connection are tracked
    /// when connecting to a existing browser instance with the devtools websocket url
    /// This function fetches existing targets on the browser and adds them as pages internally
    ///
    /// The pages are not guaranteed to be ready as soon as the function returns
    /// You should wait a few millis if you need to use a page
    /// Returns [TargetInfo]
    pub async fn fetch_targets(&mut self) -> Result<Vec<TargetInfo>> {
        let (tx, rx) = oneshot_channel();

        self.sender.clone().send(HandlerMessage::FetchTargets(tx)).await?;

        rx.await?
    }

    /// Request for the browser to close completely.
    ///
    /// If the browser was spawned by [`Browser::launch`], it is recommended to wait for the
    /// spawned instance exit, to avoid "zombie" processes ([`Browser::wait`],
    /// [`Browser::wait_sync`], [`Browser::try_wait`]).
    /// [`Browser::drop`] waits automatically if needed.
    pub async fn close(&mut self) -> Result<CloseReturns> {
        self.begin_owned_termination();
        let (tx, rx) = oneshot_channel();

        self.sender.clone().send(HandlerMessage::CloseBrowser(tx)).await?;

        rx.await?
    }

    /// Asynchronously wait for the spawned chromium instance to exit completely.
    ///
    /// The instance is spawned by [`Browser::launch`]. `wait` is usually called after
    /// [`Browser::close`]. You can call this explicitly to collect the process and avoid
    /// "zombie" processes.
    ///
    /// This call has no effect if this [`Browser`] did not spawn any chromium instance (e.g.
    /// connected to an existing browser through [`Browser::connect`])
    pub async fn wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(child) = self.own_child() {
            Ok(Some(child.wait().await?))
        } else {
            Ok(None)
        }
    }

    /// If the spawned chromium instance has completely exited, wait for it.
    ///
    /// The instance is spawned by [`Browser::launch`]. `try_wait` is usually called after
    /// [`Browser::close`]. You can call this explicitly to collect the process and avoid
    /// "zombie" processes.
    ///
    /// This call has no effect if this [`Browser`] did not spawn any chromium instance (e.g.
    /// connected to an existing browser through [`Browser::connect`])
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(child) = self.own_child() {
            child.try_wait()
        } else {
            Ok(None)
        }
    }

    /// Get the spawned chromium instance
    ///
    /// The instance is spawned by [`Browser::launch`]. The result is a [`async_process::Child`]
    /// value.
    ///A
    /// You may use [`async_process::Child::as_mut_inner`] to retrieve the concrete implementation
    /// for the selected runtime.
    ///
    /// This call has no effect if this [`Browser`] did not spawn any chromium instance (e.g.
    /// connected to an existing browser through [`Browser::connect`])
    ///
    /// It returns `None` in a process forked from the one that spawned the instance. So do
    /// [`Browser::wait`], [`Browser::try_wait`] and [`Browser::kill`], and a drop there leaves the
    /// instance running: only the process that spawned it ends it.
    pub fn get_mut_child(&mut self) -> Option<&mut Child> {
        self.own_child()?.runtime_mut()
    }

    /// The native-wait child of a managed launch, in its spawning process.
    pub fn get_mut_managed_child(&mut self) -> Option<&mut ManagedChild> {
        self.own_child()?.managed_mut()
    }

    /// Whether this process owns a launched instance, for either wait backend.
    pub fn has_owned_process(&self) -> bool {
        self.child.as_ref().is_some_and(SpawnedChild::spawned_here)
    }

    /// The unreaped child ID for either wait backend, in the spawning process.
    pub fn process_id(&self) -> Option<u32> {
        self.child
            .as_ref()
            .filter(|child| child.spawned_here())
            .and_then(SpawnedChild::id)
    }

    /// The spawned chromium instance, in the process that spawned it. Every call that waits for
    /// the instance or ends it goes through here.
    fn own_child(&mut self) -> Option<&mut SpawnedChild> {
        self.child.as_mut().filter(|child| child.spawned_here())
    }

    /// Whether this [`Browser`] is a copy, in a forked process, of one that spawned a chromium
    /// instance: the instance exists, and another process spawned it.
    ///
    /// It is `false` in the process that spawned the instance, and for a [`Browser`] that
    /// spawned none (e.g. connected to an existing browser through [`Browser::connect`]).
    pub fn spawned_elsewhere(&self) -> bool {
        self.child.as_ref().is_some_and(|child| !child.spawned_here())
    }

    /// Forcibly kill the spawned chromium instance
    ///
    /// The instance is spawned by [`Browser::launch`]. `kill` will automatically wait for the child
    /// process to exit to avoid "zombie" processes.
    ///
    /// This method is provided to help if the browser does not close by itself. You should prefer
    /// to use [`Browser::close`].
    ///
    /// This call has no effect if this [`Browser`] did not spawn any chromium instance (e.g.
    /// connected to an existing browser through [`Browser::connect`])
    pub async fn kill(&mut self) -> Option<io::Result<()>> {
        self.begin_owned_termination();
        match self.own_child() {
            Some(child) => Some(child.kill().await),
            None => None,
        }
    }

    /// If not launched as incognito this creates a new incognito browser
    /// context. After that this browser exists within the incognito session.
    /// New pages created while being in incognito mode will also run in the
    /// incognito context. Incognito contexts won't share cookies/cache with
    /// other browser contexts.
    pub async fn start_incognito_context(&mut self) -> Result<&mut Self> {
        if !self.is_incognito_configured() {
            let browser_context_id = self
                .create_browser_context(CreateBrowserContextParams::default())
                .await?;
            self.browser_context = BrowserContext::from(browser_context_id);
            self.sender
                .clone()
                .send(HandlerMessage::InsertContext(self.browser_context.clone()))
                .await?;
        }

        Ok(self)
    }

    /// If a incognito session was created with
    /// `Browser::start_incognito_context` this disposes this context.
    ///
    /// # Note This will also dispose all pages that were running within the
    /// incognito context.
    pub async fn quit_incognito_context(&mut self) -> Result<&mut Self> {
        if let Some(id) = self.browser_context.take() {
            self.dispose_browser_context(id.clone()).await?;
            self.sender
                .clone()
                .send(HandlerMessage::DisposeContext(BrowserContext::from(id)))
                .await?;
        }
        Ok(self)
    }

    /// Whether incognito mode was configured from the start
    fn is_incognito_configured(&self) -> bool {
        self.config.as_ref().map(|c| c.incognito).unwrap_or_default()
    }

    /// Returns the address of the websocket this browser is attached to
    pub fn websocket_address(&self) -> &String {
        &self.debug_ws_url
    }

    /// Open one more WebSocket to [`Self::websocket_address`], for a second CDP client of the
    /// same browser. It sends the headers of [`Self::connect_with_headers`].
    pub async fn open_websocket(&self) -> Result<CdpSocket> {
        crate::conn::open_websocket(&self.debug_ws_url, &self.connect_headers, None).await
    }

    /// For a browser that was launched on a private debugging pipe: a future that opens one
    /// more CDP client of that pipe. `None` for every other browser: such a browser has a
    /// WebSocket address, and a client connects to [`Self::websocket_address`].
    #[cfg(unix)]
    pub fn pipe_client(&self) -> Option<impl Future<Output = Result<crate::pipe::PipeClient>> + Send + use<>> {
        let hub = self.pipe_hub.clone()?;
        Some(async move { hub.open_client().await })
    }

    /// Whether the BrowserContext is incognito.
    pub fn is_incognito(&self) -> bool {
        self.is_incognito_configured() || self.browser_context.is_incognito()
    }

    /// The config of the spawned chromium instance if any.
    pub fn config(&self) -> Option<&BrowserConfig> {
        self.config.as_ref()
    }

    /// Create a new browser page
    pub async fn new_page(&self, params: impl Into<CreateTargetParams>) -> Result<Page> {
        let (tx, rx) = oneshot_channel();
        let mut params = params.into();
        if let Some(id) = self.browser_context.id() {
            if params.browser_context_id.is_none() {
                params.browser_context_id = Some(id.clone());
            }
        }

        self.sender.clone().send(HandlerMessage::CreatePage(params, tx)).await?;

        rx.await?
    }

    /// Version information about the browser
    pub async fn version(&self) -> Result<GetVersionReturns> {
        Ok(self.execute(GetVersionParams::default()).await?.result)
    }

    /// Returns the user agent of the browser
    pub async fn user_agent(&self) -> Result<String> {
        Ok(self.version().await?.user_agent)
    }

    /// Call a browser method.
    pub async fn execute<T: Command>(&self, cmd: T) -> Result<CommandResponse<T::Response>> {
        let (tx, rx) = oneshot_channel();
        let method = cmd.identifier();
        let msg = CommandMessage::new(cmd, tx)?;

        self.sender.clone().send(HandlerMessage::Command(msg)).await?;
        let resp = rx.await??;
        to_command_response::<T>(resp, method)
    }

    /// Return all of the pages of the browser
    pub async fn pages(&self) -> Result<Vec<Page>> {
        let (tx, rx) = oneshot_channel();
        self.sender.clone().send(HandlerMessage::GetPages(tx)).await?;
        Ok(rx.await?)
    }

    /// Return page of given target_id
    pub async fn get_page(&self, target_id: TargetId) -> Result<Page> {
        let (tx, rx) = oneshot_channel();
        self.sender.clone().send(HandlerMessage::GetPage(target_id, tx)).await?;
        rx.await?.ok_or(CdpError::NotFound)
    }

    /// Set listener for browser event
    pub async fn event_listener<T: IntoEventKind>(&self) -> Result<EventStream<T>> {
        let (tx, rx) = unbounded();
        self.sender
            .clone()
            .send(HandlerMessage::AddEventListener(EventListenerRequest::new::<T>(tx)))
            .await?;

        Ok(EventStream::new(rx))
    }

    /// Creates a new empty browser context.
    pub async fn create_browser_context(&self, params: CreateBrowserContextParams) -> Result<BrowserContextId> {
        let response = self.execute(params).await?;
        Ok(response.result.browser_context_id)
    }

    /// Deletes a browser context.
    pub async fn dispose_browser_context(&self, browser_context_id: impl Into<BrowserContextId>) -> Result<()> {
        self.execute(DisposeBrowserContextParams::new(browser_context_id))
            .await?;

        Ok(())
    }

    /// Clears cookies.
    pub async fn clear_cookies(&self) -> Result<()> {
        self.execute(ClearCookiesParams::default()).await?;
        Ok(())
    }

    /// Returns all browser cookies.
    pub async fn get_cookies(&self) -> Result<Vec<Cookie>> {
        Ok(self.execute(GetCookiesParams::default()).await?.result.cookies)
    }

    /// Sets given cookies.
    pub async fn set_cookies(&self, mut cookies: Vec<CookieParam>) -> Result<&Self> {
        for cookie in &mut cookies {
            if let Some(url) = cookie.url.as_ref() {
                crate::page::validate_cookie_url(url)?;
            }
        }

        self.execute(SetCookiesParams::new(cookies)).await?;
        Ok(self)
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        // In a process forked from the one that spawned the instance, the handle is a copy.
        // Dropping it would kill the instance, which `kill_on_drop` asks the runtime to do, so
        // the copy is leaked instead.
        if let Some(copy) = self.child.take_if(|child| !child.spawned_here()) {
            std::mem::forget(copy);
        }
        // A caller that spawned the instance with `kill_on_drop(false)` stops it itself: the
        // runtime kills nothing, so there is nothing to warn about.
        if let Some(child) = self.child.as_mut().filter(|child| child.killed_on_drop()) {
            if let Ok(Some(_)) = child.try_wait() {
                // Already exited, do nothing. Usually occurs after using the method close or kill.
            } else {
                // The child has the `kill_on_drop` property, so the runtime kills it. It cannot be
                // done here, since the method is async.
                //
                // On Unix the runtime reaps the process in the background, so it leaves no resource
                // locked. The runtime gives no guarantee as to when the reap occurs, so a caller
                // does better to close the browser itself, and is warned here.
                tracing::warn!("Browser was not closed manually, it will be killed automatically in the background");
            }
        }
    }
}

/// Resolve devtools WebSocket URL from the provided browser process
///
/// If an error occurs, it returns the browser's stderr output.
///
/// The URL resolution fails if:
/// - [`CdpError::LaunchTimeout`]: `timeout_fut` completes, this corresponds to a timeout
/// - [`CdpError::LaunchExit`]: the browser process exits (or is killed)
/// - [`CdpError::LaunchIo`]: an input/output error occurs when await the process exit or reading
///   the browser's stderr: end of stream, invalid UTF-8, other
async fn ws_url_from_output(
    child_process: &mut SpawnedChild,
    timeout_fut: impl Future<Output = ()> + Unpin,
) -> Result<String> {
    use futures::{AsyncBufReadExt, FutureExt};
    let mut timeout_fut = timeout_fut.fuse();
    let stderr = child_process.take_stderr().expect("no stderror");
    let mut stderr_bytes = Vec::<u8>::new();
    let mut exit_status_fut = Box::pin(child_process.wait()).fuse();
    let mut buf = futures::io::BufReader::new(stderr);
    loop {
        select! {
            _ = timeout_fut => return Err(CdpError::LaunchTimeout(BrowserStderr::new(stderr_bytes))),
            exit_status = exit_status_fut => {
                return Err(match exit_status {
                    Err(e) => CdpError::LaunchIo(e, BrowserStderr::new(stderr_bytes)),
                    Ok(exit_status) => CdpError::LaunchExit(exit_status, BrowserStderr::new(stderr_bytes)),
                })
            },
            read_res = buf.read_until(b'\n', &mut stderr_bytes).fuse() => {
                match read_res {
                    Err(e) => return Err(CdpError::LaunchIo(e, BrowserStderr::new(stderr_bytes))),
                    Ok(byte_count) => {
                        if byte_count == 0 {
                            let e = io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected end of stream");
                            return Err(CdpError::LaunchIo(e, BrowserStderr::new(stderr_bytes)));
                        }
                        let start_offset = stderr_bytes.len() - byte_count;
                        let new_bytes = &stderr_bytes[start_offset..];
                        match std::str::from_utf8(new_bytes) {
                            Err(_) => {
                                let e = io::Error::new(io::ErrorKind::InvalidData, "stream did not contain valid UTF-8");
                                return Err(CdpError::LaunchIo(e, BrowserStderr::new(stderr_bytes)));
                            }
                            Ok(line) => {
                                if let Some((_, ws)) = line.rsplit_once("listening on ") {
                                    if ws.starts_with("ws") && ws.contains("devtools/browser") {
                                        return Ok(ws.trim().to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(all(test, unix))]
#[allow(unsafe_code)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::async_process::{Command, Stdio};

    unsafe extern "C" {
        fn fork() -> i32;
        fn _exit(code: i32) -> !;
        fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
        fn kill(pid: i32, signal: i32) -> i32;
    }

    /// A browser whose spawned instance is a `cat` that waits on its standard input.
    fn browser_with_a_waiting_instance() -> Browser {
        browser_with_an_instance_of(Command::new("cat").stdin(Stdio::piped()))
    }

    fn browser_with_an_instance_of(command: &mut Command) -> Browser {
        let child = command.spawn().expect("cat must start");
        Browser {
            owned_termination: std::sync::Arc::default(),
            sender: channel(1).0,
            config: None,
            child: Some(SpawnedChild::Runtime(child)),
            debug_ws_url: String::new(),
            connect_headers: ConnectHeaders::default(),
            browser_context: BrowserContext::default(),
            pipe_hub: None,
        }
    }

    /// The address of a WebSocket server that sends each of its first two clients one text
    /// message of `size` bytes in one frame.
    async fn server_of_one_message(size: usize) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("listener address");
        tokio::spawn(async move {
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.expect("client");
                // ~keep A client that refuses the frame stops reading, so its write never ends:
                // ~keep each client has its own task.
                tokio::spawn(async move {
                    let mut socket = async_tungstenite::tokio::accept_async(stream).await.expect("handshake");
                    let _ = socket
                        .send(async_tungstenite::tungstenite::Message::Text("a".repeat(size).into()))
                        .await;
                });
            }
        });
        format!("ws://{address}")
    }

    /// An independent client of a browser with a debugging port has the default limits of the
    /// WebSocket: a message over the frame limit of 16 MiB ends the client with an error. The
    /// child-target controller of the request firewall is such a client. The connection of the
    /// handler has no limit and reads the same message whole.
    #[tokio::test]
    async fn an_independent_websocket_client_refuses_a_message_over_the_frame_limit() {
        use async_tungstenite::tungstenite::Error as WsError;
        use futures::StreamExt;

        const OVER_THE_FRAME_LIMIT: usize = (16 << 20) + 1;
        const WAIT: Duration = Duration::from_secs(60);

        let browser = Browser {
            owned_termination: std::sync::Arc::default(),
            sender: channel(1).0,
            config: None,
            child: None,
            debug_ws_url: server_of_one_message(OVER_THE_FRAME_LIMIT).await,
            connect_headers: ConnectHeaders::default(),
            browser_context: BrowserContext::default(),
            pipe_hub: None,
        };

        // ~keep The firewall opens its client with this call, on the address of the browser.
        let mut independent = browser.open_websocket().await.expect("independent client");
        let refused = tokio::time::timeout(WAIT, independent.next())
            .await
            .expect("the independent client must answer");
        assert!(
            matches!(refused, Some(Err(WsError::Capacity(_)))),
            "a message over the frame limit must end the independent client with a capacity error"
        );

        let mut handler_client = Connection::<CdpEventMessage>::connect(browser.websocket_address())
            .await
            .expect("client of the handler");
        let whole = tokio::time::timeout(WAIT, handler_client.next())
            .await
            .expect("the client of the handler must answer");
        // ~keep The message is not a protocol message, so the connection gives its whole text
        // ~keep back in the error.
        let whole_size = match whole {
            Some(Err(CdpError::InvalidMessage(text, _))) => Some(text.len()),
            _ => None,
        };
        assert_eq!(
            whole_size,
            Some(OVER_THE_FRAME_LIMIT),
            "the client of the handler must read the whole message"
        );
    }

    /// Collects the message of every event.
    struct Messages(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl tracing::field::Visit for Messages {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0
                    .lock()
                    .expect("the messages must not be poisoned")
                    .push(format!("{value:?}"));
            }
        }
    }

    impl tracing::Subscriber for Messages {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            event.record(&mut Messages(self.0.clone()));
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    /// The messages logged on this thread while `browser` is dropped.
    fn messages_of_the_drop(browser: Browser) -> Vec<String> {
        let messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let guard = tracing::subscriber::set_default(Messages(messages.clone()));
        drop(browser);
        drop(guard);
        std::mem::take(&mut *messages.lock().expect("the messages must not be poisoned"))
    }

    /// The drop of a browser warns that the runtime kills the running instance only when the
    /// runtime does. A caller that spawned the instance with `kill_on_drop(false)` stops it
    /// itself, and its drop logs no warning.
    #[tokio::test]
    async fn dropping_a_browser_warns_of_a_kill_only_when_the_runtime_kills_the_instance() {
        const WARNING: &str = "Browser was not closed manually";

        let killed = messages_of_the_drop(browser_with_a_waiting_instance());
        assert!(
            killed.iter().any(|message| message.contains(WARNING)),
            "the drop of a running instance the runtime kills must warn: {killed:?}"
        );

        let kept = messages_of_the_drop(browser_with_an_instance_of(
            Command::new("cat").stdin(Stdio::piped()).kill_on_drop(false),
        ));
        assert!(
            !kept.iter().any(|message| message.contains(WARNING)),
            "the drop of an instance its caller stops must not warn of a kill: {kept:?}"
        );
    }

    /// Wait up to ten seconds for the forked child `pid` and return its wait status. A child that
    /// has not left by then is killed, and the status is the one of that kill.
    fn wait_for_forked_child(pid: i32) -> i32 {
        const NO_HANG: i32 = 1;
        const KILL: i32 = 9;
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut status = 0;
        // SAFETY: `pid` is a child of this process and `status` is writable.
        while unsafe { waitpid(pid, &raw mut status, NO_HANG) } == 0 {
            if Instant::now() >= deadline {
                // SAFETY: as above; the child is not reaped yet, so the pid is still its own.
                unsafe {
                    kill(pid, KILL);
                    waitpid(pid, &raw mut status, 0);
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        status
    }

    /// A process forked from the one that spawned a browser holds a copy of the browser. It gets
    /// no child from it, its `kill` and `try_wait` do nothing, and its drop leaves the instance
    /// running.
    #[tokio::test]
    async fn a_forked_process_does_not_end_the_instance_its_parent_spawned() {
        let mut browser = browser_with_a_waiting_instance();

        // SAFETY: the forked child has one thread. It uses its copy of the browser and leaves
        // through `_exit`, so it never returns into the test harness.
        let forked = unsafe { fork() };
        assert!(forked >= 0, "fork must work");
        if forked == 0 {
            let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let a_copy = browser.spawned_elsewhere();
                let has_child = browser.get_mut_child().is_some();
                let killed = futures::executor::block_on(browser.kill()).is_some();
                let waited = !matches!(browser.try_wait(), Ok(None));
                drop(browser);
                i32::from(has_child) | (i32::from(killed) << 1) | (i32::from(waited) << 2) | (i32::from(!a_copy) << 3)
            }));
            // SAFETY: leaves the forked child at once, with no exit function of the parent.
            unsafe { _exit(found.unwrap_or(64)) }
        }
        let status = wait_for_forked_child(forked);

        let still_runs = matches!(browser.try_wait(), Ok(None));
        let own_child = browser.get_mut_child().is_some();
        let a_copy_here = browser.spawned_elsewhere();
        let killed_here = browser.kill().await;
        assert_eq!(
            status, 0,
            "the forked process must get no child, kill nothing, wait for nothing and see a copy (wait status {status})"
        );
        assert!(
            !a_copy_here,
            "the browser is no copy in the process that spawned the instance"
        );
        assert!(
            still_runs,
            "the instance must still run after a forked process killed and dropped its copy of the browser"
        );
        assert!(
            own_child,
            "the process that spawned the instance must still get its child"
        );
        assert!(
            matches!(killed_here, Some(Ok(()))),
            "the process that spawned the instance must still be able to kill it: {killed_here:?}"
        );
    }
}
