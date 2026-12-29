use std::collections::VecDeque;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::ready;

use async_tungstenite::stream::Stream as MaybeTls;
use async_tungstenite::tungstenite::Error as WsError;
use async_tungstenite::tungstenite::Message as WsMessage;
use async_tungstenite::tungstenite::error::{ProtocolError, SubProtocolError, UrlError};
use async_tungstenite::tungstenite::handshake::client::{Response, generate_key};
use async_tungstenite::tungstenite::handshake::derive_accept_key;
use async_tungstenite::tungstenite::handshake::machine::TryParse;
use async_tungstenite::tungstenite::http::{HeaderMap, HeaderName, StatusCode, Uri};
use async_tungstenite::tungstenite::protocol::Role;
use async_tungstenite::{WebSocketStream, tungstenite::protocol::WebSocketConfig};
use futures::io::{AsyncReadExt, AsyncWriteExt};
use futures::stream::Stream;
use futures::task::{Context, Poll};
use futures::{SinkExt, StreamExt};
use rustls_platform_verifier::BuilderVerifierExt;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::{TlsConnector, rustls};

use async_tungstenite::tokio::{ConnectStream, TokioAdapter};
use chromiumoxide_cdp::cdp::browser_protocol::target::SessionId;
use chromiumoxide_types::{CallId, EventMessage, Message, MethodCall, MethodId};
use tokio::net::TcpStream;

use crate::error::CdpError;
use crate::error::Result;

/// Exchanges the messages with the websocket
#[must_use = "streams do nothing unless polled"]
#[derive(Debug)]
pub struct Connection<T: EventMessage> {
    /// Queue of commands to send.
    pending_commands: VecDeque<MethodCall>,
    /// The websocket of the chromium instance
    ws: CdpSocket,
    /// The identifier for a specific command
    next_id: usize,
    needs_flush: bool,
    /// The message that is currently being proceessed
    pending_flush: Option<MethodCall>,
    _marker: PhantomData<T>,
}

impl<T: EventMessage + Unpin> Connection<T> {
    pub async fn connect(debug_ws_url: impl AsRef<str>) -> Result<Self> {
        Self::connect_with_headers(debug_ws_url, &ConnectHeaders::default()).await
    }

    pub(crate) async fn connect_with_headers(debug_ws_url: impl AsRef<str>, headers: &ConnectHeaders) -> Result<Self> {
        let config = WebSocketConfig::default().max_message_size(None).max_frame_size(None);

        let ws = open_websocket(debug_ws_url.as_ref(), headers, Some(config)).await?;

        Ok(Self {
            pending_commands: Default::default(),
            ws,
            next_id: 0,
            needs_flush: false,
            pending_flush: None,
            _marker: Default::default(),
        })
    }
}

/// The headers that the caller adds to each WebSocket handshake with one browser. The values
/// are credentials, so `Debug` prints the names only.
#[derive(Clone, Default)]
pub(crate) struct ConnectHeaders(HeaderMap);

impl ConnectHeaders {
    pub(crate) fn new(mut headers: HeaderMap) -> Self {
        headers.values_mut().for_each(|value| value.set_sensitive(true));
        Self(headers)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for ConnectHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// The WebSocket of one CDP client, over TCP or over TLS.
pub type CdpSocket = WebSocketStream<ConnectStream>;

/// The largest response head that this crate's own handshake reads.
const MAX_RESPONSE_HEAD: usize = 16 * 1024;

/// Open a WebSocket to `url`, with `headers` added to the handshake request.
///
/// A `wss` address is reached over TLS, and the platform's verifier checks the certificate and
/// the host name. It is refused on Android.
///
/// With headers, and for every `wss` address, this crate writes the request and reads the
/// response itself: `tungstenite` logs the request it builds, URL query and header values
/// included, at trace level to the `log` crate, and no setting turns that record off. Such a
/// handshake does not follow a redirect, so the headers reach the host of `url` only.
pub(crate) async fn open_websocket(
    url: &str,
    headers: &ConnectHeaders,
    config: Option<WebSocketConfig>,
) -> Result<CdpSocket> {
    let tls = if is_wss(url) {
        Some(platform_tls_connector()?)
    } else {
        None
    };
    connect(url, headers, config, tls).await
}

fn is_wss(url: &str) -> bool {
    url.parse::<Uri>().is_ok_and(|uri| uri.scheme_str() == Some("wss"))
}

/// The TLS client of a `wss` handshake: the platform's certificate check and the process's
/// crypto provider, else aws-lc-rs.
///
/// The provider is named here because `ClientConfig::builder` panics in a process that compiles
/// two providers in and installs neither.
fn platform_tls_connector() -> Result<TlsConnector> {
    // ~keep The Android verifier panics unless the application initialised it through the JVM with a
    // ~keep Kotlin component on its class path, which neither this crate nor crawlberg's bindings do.
    if cfg!(target_os = "android") {
        return Err(CdpError::msg(
            "a wss:// address is not supported on Android: the platform certificate verifier is not initialised",
        ));
    }
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .and_then(BuilderVerifierExt::with_platform_verifier)
        .map_err(|error| async_tungstenite::tungstenite::Error::Io(std::io::Error::other(error)))?
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

async fn connect(
    url: &str,
    headers: &ConnectHeaders,
    config: Option<WebSocketConfig>,
    tls: Option<TlsConnector>,
) -> Result<CdpSocket> {
    // Boxed: the TLS layers would otherwise deepen the layout of every future that can connect.
    if headers.is_empty() && !is_wss(url) {
        let connect = async_tungstenite::tokio::connect_async_with_config(url, config);
        let (ws, _) = Box::pin(connect).await?;
        return Ok(ws);
    }
    Ok(Box::pin(upgrade(url, &headers.0, config, tls)).await?)
}

async fn upgrade(
    url: &str,
    headers: &HeaderMap,
    config: Option<WebSocketConfig>,
    tls: Option<TlsConnector>,
) -> std::result::Result<CdpSocket, WsError> {
    let unsupported = || WsError::Url(UrlError::UnsupportedUrlScheme);
    let uri: Uri = url.parse().map_err(|_| unsupported())?;
    let (tls, default_port) = match uri.scheme_str() {
        Some("ws") => (None, 80),
        // ~keep Never fall back to a plain connection: the headers and the URL are credentials.
        Some("wss") => (Some(tls.ok_or(WsError::Url(UrlError::TlsFeatureNotEnabled))?), 443),
        _ => return Err(unsupported()),
    };
    let no_host = || WsError::Url(UrlError::NoHostName);
    let authority = uri.authority().ok_or_else(no_host)?.as_str();
    let host_header = authority.rsplit('@').next().unwrap_or(authority);
    let host = uri
        .host()
        .ok_or_else(no_host)?
        .trim_start_matches('[')
        .trim_end_matches(']');
    let socket = TcpStream::connect((host, uri.port_u16().unwrap_or(default_port))).await?;
    let mut socket = match tls {
        None => MaybeTls::Plain(TokioAdapter::new(socket)),
        Some(connector) => {
            let name = ServerName::try_from(host.to_owned()).map_err(|_| no_host())?;
            MaybeTls::Tls(TokioAdapter::new(connector.connect(name, socket).await?))
        }
    };

    let key = generate_key();
    let path = uri.path_and_query().map_or("/", |path| path.as_str());
    let mut request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n"
    )
    .into_bytes();
    for (name, value) in headers {
        request.extend_from_slice(name.as_str().as_bytes());
        request.extend_from_slice(b": ");
        request.extend_from_slice(value.as_bytes());
        request.extend_from_slice(b"\r\n");
    }
    request.extend_from_slice(b"\r\n");
    socket.write_all(&request).await?;
    // The TLS layer buffers what it is given.
    socket.flush().await?;

    let (response, rest) = read_response_head(&mut socket).await?;
    verify_upgrade(response, &key)?;
    Ok(WebSocketStream::from_partially_read(socket, rest, Role::Client, config).await)
}

/// Read the response head, and return it with the bytes that arrived after it.
async fn read_response_head(socket: &mut ConnectStream) -> std::result::Result<(Response, Vec<u8>), WsError> {
    let mut received = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let read = socket.read(&mut chunk).await?;
        if read == 0 {
            return Err(WsError::Protocol(ProtocolError::HandshakeIncomplete));
        }
        received.extend_from_slice(&chunk[..read]);
        if let Some((size, response)) = Response::try_parse(&received)? {
            let rest = received.split_off(size);
            return Ok((response, rest));
        }
        if received.len() > MAX_RESPONSE_HEAD {
            return Err(WsError::AttackAttempt);
        }
    }
}

/// The checks of RFC 6455 section 4.1 on the answer to a handshake that asked for no
/// subprotocol and no extension.
fn verify_upgrade(response: Response, key: &str) -> std::result::Result<(), WsError> {
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        return Err(WsError::Http(Box::new(response)));
    }
    let header = |name: &str| response.headers().get(name).and_then(|value| value.to_str().ok());
    if !header("upgrade").is_some_and(|value| value.eq_ignore_ascii_case("websocket")) {
        return Err(WsError::Protocol(ProtocolError::MissingUpgradeWebSocketHeader));
    }
    if !header("connection").is_some_and(|value| value.eq_ignore_ascii_case("upgrade")) {
        return Err(WsError::Protocol(ProtocolError::MissingConnectionUpgradeHeader));
    }
    if header("sec-websocket-accept") != Some(derive_accept_key(key.as_bytes()).as_str()) {
        return Err(WsError::Protocol(ProtocolError::SecWebSocketAcceptKeyMismatch));
    }
    if response.headers().contains_key("sec-websocket-extensions") {
        let header = HeaderName::from_static("sec-websocket-extensions");
        return Err(WsError::Protocol(ProtocolError::InvalidHeader(header.into())));
    }
    if response.headers().contains_key("sec-websocket-protocol") {
        let unrequested = SubProtocolError::ServerSentSubProtocolNoneRequested;
        return Err(WsError::Protocol(ProtocolError::SecWebSocketSubProtocolError(
            unrequested,
        )));
    }
    Ok(())
}

impl<T: EventMessage> Connection<T> {
    fn next_call_id(&mut self) -> CallId {
        let id = CallId::new(self.next_id);
        self.next_id = self.next_id.wrapping_add(1);
        id
    }

    /// Queue in the command to send over the socket and return the id for this
    /// command
    pub fn submit_command(
        &mut self,
        method: MethodId,
        session_id: Option<SessionId>,
        params: serde_json::Value,
    ) -> serde_json::Result<CallId> {
        let id = self.next_call_id();
        let call = MethodCall {
            id,
            method,
            session_id: session_id.map(Into::into),
            params,
        };
        self.pending_commands.push_back(call);
        Ok(id)
    }

    /// flush any processed message and start sending the next over the conn
    /// sink
    fn start_send_next(&mut self, cx: &mut Context<'_>) -> Result<()> {
        if self.needs_flush {
            if let Poll::Ready(Ok(())) = self.ws.poll_flush_unpin(cx) {
                self.needs_flush = false;
            }
        }
        if self.pending_flush.is_none() && !self.needs_flush {
            if let Some(cmd) = self.pending_commands.pop_front() {
                tracing::trace!("Sending {:?}", cmd);
                let msg = serde_json::to_string(&cmd)?;
                self.ws.start_send_unpin(msg.into())?;
                self.pending_flush = Some(cmd);
            }
        }
        Ok(())
    }
}

impl<T: EventMessage + Unpin> Stream for Connection<T> {
    type Item = Result<Message<T>>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let pin = self.get_mut();

        loop {
            // queue in the next message if not currently flushing
            if let Err(err) = pin.start_send_next(cx) {
                return Poll::Ready(Some(Err(err)));
            }

            // send the message
            if let Some(call) = pin.pending_flush.take() {
                if pin.ws.poll_ready_unpin(cx).is_ready() {
                    pin.needs_flush = true;
                    // try another flush
                    continue;
                } else {
                    pin.pending_flush = Some(call);
                }
            }

            break;
        }

        // read from the ws
        match ready!(pin.ws.poll_next_unpin(cx)) {
            Some(Ok(WsMessage::Text(text))) => {
                let ready = match parse_message::<Message<T>>(&text) {
                    Ok(msg) => {
                        tracing::trace!("Received {:?}", msg);
                        Ok(msg)
                    }
                    Err(err) => {
                        let msg = text.as_str().to_string();
                        tracing::debug!(target: "chromiumoxide::conn::raw_ws::parse_errors", msg, "Failed to parse raw WS message {}", err);
                        Err(CdpError::InvalidMessage(text.as_str().to_string(), err))
                    }
                };
                Poll::Ready(Some(ready))
            }
            Some(Ok(WsMessage::Close(_))) => Poll::Ready(None),
            // ignore ping and pong
            Some(Ok(WsMessage::Ping(_))) | Some(Ok(WsMessage::Pong(_))) => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            Some(Ok(msg)) => Poll::Ready(Some(Err(CdpError::UnexpectedWsMessage(msg)))),
            Some(Err(err)) => Poll::Ready(Some(Err(CdpError::Ws(err)))),
            None => {
                // ws connection closed
                Poll::Ready(None)
            }
        }
    }
}

/// Parse one protocol message, as the connection parses each message it receives.
///
/// Chrome writes a JavaScript string as the page built it, so one half of a surrogate pair
/// arrives as a lone `\ud83d` escape. `serde_json` refuses that escape in a `String`, so the
/// whole reply or event was lost and the command that waited for it waited until its timeout.
/// Such a message is parsed again with each unpaired half replaced by U+FFFD, which is what
/// [`String::from_utf16_lossy`] makes of it.
///
/// A message that `serde_json` reads is returned as `serde_json` read it: the text is searched
/// and parsed a second time only after a refusal.
pub fn parse_message<M: serde::de::DeserializeOwned>(text: &str) -> serde_json::Result<M> {
    serde_json::from_str(text).or_else(|initial_error| {
        let repaired = replace_unpaired_surrogate_escapes(text);
        let text = repaired.as_deref().unwrap_or(text);
        let error = if repaired.is_some() {
            match serde_json::from_str(text) {
                Ok(message) => return Ok(message),
                Err(error) => error,
            }
        } else {
            initial_error
        };
        match compatible_network_policy(text) {
            Some(message) => serde_json::from_value(message),
            None => Err(error),
        }
    })
}

// ~keep Chrome 155 renamed this field with the same five policy values; the CDP 0.9.1 DTO
// still requires its legacy name. Alias only failed request-extra-info messages, never invent a policy.
fn compatible_network_policy(text: &str) -> Option<serde_json::Value> {
    serde_json::from_str::<DuplicateGuard>(text).ok()?;
    let mut message: serde_json::Value = serde_json::from_str(text).ok()?;
    if message.get("method")?.as_str()? != "Network.requestWillBeSentExtraInfo" {
        return None;
    }
    let state = message
        .get_mut("params")?
        .get_mut("clientSecurityState")?
        .as_object_mut()?;
    if state.contains_key("privateNetworkRequestPolicy") {
        return None;
    }
    let policy = state.remove("localNetworkAccessRequestPolicy")?;
    state.insert("privateNetworkRequestPolicy".to_owned(), policy);
    Some(message)
}

// ~keep Value keeps the last duplicate key. Validate before aliasing so a typed refusal
// cannot become acceptance after request or security metadata has been silently overwritten.
struct DuplicateGuard;

impl<'de> serde::Deserialize<'de> for DuplicateGuard {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_any(Self)
    }
}

impl<'de> serde::de::Visitor<'de> for DuplicateGuard {
    type Value = Self;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("JSON without duplicate object keys")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> std::result::Result<Self, A::Error> {
        let mut keys = std::collections::HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                return Err(serde::de::Error::custom("duplicate JSON object key"));
            }
            map.next_value::<Self>()?;
        }
        Ok(self)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut sequence: A) -> std::result::Result<Self, A::Error> {
        while sequence.next_element::<Self>()?.is_some() {}
        Ok(self)
    }

    fn visit_bool<E>(self, _value: bool) -> std::result::Result<Self, E> {
        Ok(self)
    }

    fn visit_i64<E>(self, _value: i64) -> std::result::Result<Self, E> {
        Ok(self)
    }

    fn visit_u64<E>(self, _value: u64) -> std::result::Result<Self, E> {
        Ok(self)
    }

    fn visit_f64<E>(self, _value: f64) -> std::result::Result<Self, E> {
        Ok(self)
    }

    fn visit_str<E>(self, _value: &str) -> std::result::Result<Self, E> {
        Ok(self)
    }

    fn visit_unit<E>(self) -> std::result::Result<Self, E> {
        Ok(self)
    }
}

/// The JSON `text` with every `\u` escape of an unpaired surrogate replaced by `�`, or
/// `None` when it has no such escape.
fn replace_unpaired_surrogate_escapes(text: &str) -> Option<String> {
    const HIGH: std::ops::RangeInclusive<u16> = 0xD800..=0xDBFF;
    const LOW: std::ops::RangeInclusive<u16> = 0xDC00..=0xDFFF;
    const ESCAPE_LEN: usize = 6;

    let bytes = text.as_bytes();
    let mut repaired: Option<String> = None;
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'\\' {
            at += 1;
            continue;
        }
        let Some(unit) = escaped_unit(bytes, at) else {
            // Any other escape is a backslash and one character, an escaped backslash included.
            at += 2;
            continue;
        };
        let end = at + ESCAPE_LEN;
        if HIGH.contains(&unit) && escaped_unit(bytes, end).is_some_and(|next| LOW.contains(&next)) {
            at = end + ESCAPE_LEN;
            continue;
        }
        if HIGH.contains(&unit) || LOW.contains(&unit) {
            let repaired = repaired.get_or_insert_with(|| String::with_capacity(text.len()));
            repaired.push_str(&text[copied..at]);
            repaired.push_str("\\ufffd");
            copied = end;
        }
        at = end;
    }
    let mut repaired = repaired?;
    repaired.push_str(&text[copied..]);
    Some(repaired)
}

/// The UTF-16 code unit of the `\uXXXX` escape that starts at `at`, if one starts there.
fn escaped_unit(bytes: &[u8], at: usize) -> Option<u16> {
    let escape = bytes.get(at..at + 6)?;
    if &escape[..2] != b"\\u" || !escape[2..].iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u16::from_str_radix(std::str::from_utf8(&escape[2..]).ok()?, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::{parse_message, replace_unpaired_surrogate_escapes};

    /// The string parsed from a JSON string literal with these UTF-16 code units as `\u`
    /// escapes, between an `a` and a `z`.
    fn parsed_units(units: &[u16]) -> String {
        let escapes: String = units.iter().map(|unit| format!("\\u{unit:04x}")).collect();
        parse_message::<String>(&format!("\"a{escapes}z\"")).expect("the message must parse")
    }

    /// Chrome writes half of a surrogate pair in a page's text as a lone escape. It is read as
    /// the replacement character, as `String::from_utf16_lossy` reads it, and so the reply is
    /// kept (xberg-io/crawlberg#631).
    #[test]
    fn an_unpaired_surrogate_escape_is_read_as_the_replacement_character() {
        let cases: [&[u16]; 10] = [
            &[0xD83D],
            &[0xDE00],
            &[0xDE00, 0xD83D],
            &[0xD83D, 0xD83D, 0xDE00],
            &[0xD83D, 0xDE00, 0xDE00],
            &[0xD83D, 0x0041],
            &[0xDBFF],
            &[0xDC00],
            &[0xD800, 0xDFFF, 0xD800],
            &[0xD7FF, 0xDC00, 0xE000],
        ];
        for units in cases {
            let expected = format!("a{}z", String::from_utf16_lossy(units));
            assert!(expected.contains('\u{FFFD}'), "{units:04x?} must hold an unpaired half");
            assert_eq!(parsed_units(units), expected, "{units:04x?}");
        }
    }

    #[test]
    fn a_whole_pair_and_every_other_escape_are_kept() {
        assert_eq!(parsed_units(&[0xD83D, 0xDE00]), "a\u{1F600}z");
        assert_eq!(parsed_units(&[0xD7FF, 0xE000, 0x0041]), "a\u{D7FF}\u{E000}Az");
        for (text, expected) in [
            (
                r#""an escaped backslash \\ud83d is text""#,
                "an escaped backslash \\ud83d is text",
            ),
            (r#""\\\\ud83d""#, "\\\\ud83d"),
            (r#""\"\\\/\b\f\n\r\t""#, "\"\\/\u{8}\u{c}\n\r\t"),
        ] {
            let parsed: String = parse_message(text).expect("valid JSON");
            assert_eq!(parsed, expected, "{text}");
        }
    }

    #[test]
    fn only_the_unpaired_half_of_a_reply_changes() {
        let text = r#"{"id":7,"result":{"value":"é \\ 😀 before \ud83d after \" \uDE00"},"sessionId":"S"}"#;
        let reply: serde_json::Value = parse_message(text).expect("the reply must parse");
        assert_eq!(
            reply,
            serde_json::json!({
                "id": 7,
                "result": { "value": "é \\ \u{1F600} before \u{FFFD} after \" \u{FFFD}" },
                "sessionId": "S",
            })
        );
    }

    /// An escaped backslash before `ud83d` is six characters of text. The repair of an unpaired
    /// half in the same message does not change that text.
    #[test]
    fn an_escaped_backslash_is_kept_in_a_repaired_message() {
        let parsed: String = parse_message(r#""lit \\ud83d real \ud83d""#).expect("the message must parse");
        assert_eq!(parsed, "lit \\ud83d real \u{FFFD}");
    }

    #[test]
    fn an_unpaired_half_in_an_object_key_is_read_as_the_replacement_character() {
        let text = r#"{"id":7,"result":{"k\ud83d":"v","\uDE00":1}}"#;
        let reply: serde_json::Value = parse_message(text).expect("the reply must parse");
        assert_eq!(
            reply,
            serde_json::json!({ "id": 7, "result": { "k\u{FFFD}": "v", "\u{FFFD}": 1 } })
        );
    }

    #[test]
    fn a_message_that_is_not_json_is_still_refused() {
        for text in [
            "",
            "{",
            r#""\ud83"#,
            r#""\ud83d"#,
            r#"{"id":"\ud83d"#,
            "\\",
            r#""\ud83d\u00""#,
        ] {
            assert!(parse_message::<serde_json::Value>(text).is_err(), "{text}");
        }
        let error = parse_message::<serde_json::Value>("{\"id\":}").expect_err("not JSON");
        assert_eq!(error.to_string(), "expected value at line 1 column 7");
    }

    /// A small deterministic generator (xorshift), so that a failure names its seed.
    struct Generator(u64);

    impl Generator {
        fn below(&mut self, bound: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % bound as u64) as usize
        }

        fn unit_in(&mut self, first: u16, last: u16) -> u16 {
            first + self.below(usize::from(last - first) + 1) as u16
        }

        /// One piece of the inside of a JSON string literal, and the UTF-16 code units a
        /// reader of JSON gets from it.
        fn piece(&mut self) -> (String, Vec<u16>) {
            let text = |text: &str| text.encode_utf16().collect::<Vec<u16>>();
            let escape = |unit: u16, upper: bool| {
                if upper {
                    format!("\\u{unit:04X}")
                } else {
                    format!("\\u{unit:04x}")
                }
            };
            let upper = self.below(2) == 0;
            match self.below(13) {
                0 => ("q".to_owned(), text("q")),
                1 => ("u".to_owned(), text("u")),
                2 => ("d83d".to_owned(), text("d83d")),
                3 => ("\\\\".to_owned(), text("\\")),
                4 => ("\\\"".to_owned(), text("\"")),
                5 => ("\\n".to_owned(), text("\n")),
                6 => ("\\/".to_owned(), text("/")),
                7 => ("é".to_owned(), text("é")),
                8 => ("😀".to_owned(), text("😀")),
                9 => {
                    let unit = [0x0041, 0x00E9, 0xD7FF, 0xE000, 0xFFFD, 0xFFFF][self.below(6)];
                    (escape(unit, upper), vec![unit])
                }
                10 => {
                    let (high, low) = (self.unit_in(0xD800, 0xDBFF), self.unit_in(0xDC00, 0xDFFF));
                    (
                        format!("{}{}", escape(high, upper), escape(low, !upper)),
                        vec![high, low],
                    )
                }
                11 => {
                    let high = self.unit_in(0xD800, 0xDBFF);
                    (escape(high, upper), vec![high])
                }
                _ => {
                    let low = self.unit_in(0xDC00, 0xDFFF);
                    (escape(low, upper), vec![low])
                }
            }
        }
    }

    /// Every message is read as its UTF-16 code units read with `String::from_utf16_lossy`. A
    /// message with no unpaired half is read exactly as `serde_json` alone reads it, and is not
    /// searched into a second text. A message with an unpaired half is one `serde_json` refuses.
    #[test]
    fn a_message_without_an_unpaired_half_parses_as_before() {
        let mut generator = Generator(0x9E37_79B9_7F4A_7C15);
        let (mut unchanged, mut repaired) = (0_u32, 0_u32);
        for case in 0..20_000 {
            let mut literal = String::from("\"");
            let mut units = Vec::new();
            for _ in 0..generator.below(12) {
                let (piece, piece_units) = generator.piece();
                literal.push_str(&piece);
                units.extend(piece_units);
            }
            literal.push('"');
            let message = format!(r#"{{"id":{case},"result":{{"value":{literal}}},"method":{literal}}}"#);
            let expected = String::from_utf16_lossy(&units);

            let parsed: serde_json::Value =
                parse_message(&message).unwrap_or_else(|error| panic!("case {case}: {message}: {error}"));
            assert_eq!(
                parsed,
                serde_json::json!({ "id": case, "result": { "value": expected }, "method": expected }),
                "case {case}: {message}"
            );

            let before = serde_json::from_str::<serde_json::Value>(&message);
            if String::from_utf16(&units).is_ok() {
                assert_eq!(before.ok(), Some(parsed), "case {case}: {message}");
                assert_eq!(
                    replace_unpaired_surrogate_escapes(&message),
                    None,
                    "case {case}: {message}"
                );
                unchanged += 1;
            } else {
                assert!(before.is_err(), "case {case}: serde_json must refuse {message}");
                repaired += 1;
            }
        }
        assert!(
            unchanged > 2_000 && repaired > 2_000,
            "{unchanged} unchanged, {repaired} repaired"
        );
    }

    fn security_event(field: &str, policy: &str) -> serde_json::Value {
        serde_json::json!({
            "method": "Network.requestWillBeSentExtraInfo",
            "sessionId": "probe-session",
            "params": {
                "requestId": "probe-request", "associatedCookies": [],
                "headers": {"X-Probe": "value"}, "connectTiming": {"requestTime": 1.25},
                "clientSecurityState": {
                    "initiatorIsSecureContext": true, "initiatorIPAddressSpace": "Local", field: policy
                },
                "siteHasCookieInOtherPartition": true, "appliedNetworkConditionsId": "probe-conditions"
            }
        })
    }

    fn policy_cases() -> [(
        &'static str,
        chromiumoxide_cdp::cdp::browser_protocol::network::PrivateNetworkRequestPolicy,
    ); 5] {
        use chromiumoxide_cdp::cdp::browser_protocol::network::PrivateNetworkRequestPolicy as Policy;
        [
            ("Allow", Policy::Allow),
            ("BlockFromInsecureToMorePrivate", Policy::BlockFromInsecureToMorePrivate),
            ("WarnFromInsecureToMorePrivate", Policy::WarnFromInsecureToMorePrivate),
            ("PermissionBlock", Policy::PermissionBlock),
            ("PermissionWarn", Policy::PermissionWarn),
        ]
    }

    fn assert_security_event(
        text: &str,
        policy: chromiumoxide_cdp::cdp::browser_protocol::network::PrivateNetworkRequestPolicy,
        header: &str,
    ) {
        use chromiumoxide_cdp::cdp::browser_protocol::network::{ClientSecurityState, IpAddressSpace, RequestId};
        use chromiumoxide_cdp::cdp::events::{CdpEvent, CdpEventMessage};
        use chromiumoxide_types::Message;
        let Message::Event(event) = parse_message::<Message<CdpEventMessage>>(text).expect("typed CDP event") else {
            panic!("expected an event");
        };
        assert_eq!(event.method, "Network.requestWillBeSentExtraInfo");
        assert_eq!(event.session_id.as_deref(), Some("probe-session"));
        let CdpEvent::NetworkRequestWillBeSentExtraInfo(event) = event.params else {
            panic!("expected request extra info");
        };
        assert_eq!(event.request_id, RequestId::from("probe-request".to_owned()));
        assert_eq!(event.associated_cookies, Vec::new());
        assert_eq!(
            serde_json::to_value(event.headers).expect("headers"),
            serde_json::json!({"X-Probe": header})
        );
        assert_eq!(event.connect_timing.request_time, 1.25);
        assert_eq!(
            event.client_security_state,
            Some(ClientSecurityState::new(true, IpAddressSpace::Local, policy))
        );
        assert_eq!(event.site_has_cookie_in_other_partition, Some(true));
        assert_eq!(event.applied_network_conditions_id.as_deref(), Some("probe-conditions"));
    }

    #[test]
    fn should_preserve_all_five_modern_network_policy_values_and_event_metadata() {
        for (wire, policy) in policy_cases() {
            let text = security_event("localNetworkAccessRequestPolicy", wire).to_string();
            assert_security_event(&text, policy, "value");
        }
    }

    #[test]
    fn should_preserve_all_five_legacy_network_policy_values() {
        for (wire, policy) in policy_cases() {
            let text = security_event("privateNetworkRequestPolicy", wire).to_string();
            assert_security_event(&text, policy, "value");
        }
    }

    #[test]
    fn should_keep_legacy_policy_when_both_names_are_present() {
        use chromiumoxide_cdp::cdp::browser_protocol::network::PrivateNetworkRequestPolicy;
        let mut event = security_event("privateNetworkRequestPolicy", "Allow");
        event["params"]["clientSecurityState"]["localNetworkAccessRequestPolicy"] =
            serde_json::json!("PermissionBlock");
        assert_security_event(&event.to_string(), PrivateNetworkRequestPolicy::Allow, "value");
    }

    #[test]
    fn should_reject_unknown_or_missing_network_policy_without_inventing_a_value() {
        use chromiumoxide_cdp::cdp::events::CdpEventMessage;
        use chromiumoxide_types::Message;
        let mut missing = security_event("localNetworkAccessRequestPolicy", "Allow");
        missing["params"]["clientSecurityState"]
            .as_object_mut()
            .expect("security state")
            .remove("localNetworkAccessRequestPolicy");
        let mut invalid_legacy = security_event("privateNetworkRequestPolicy", "UnknownPolicy");
        invalid_legacy["params"]["clientSecurityState"]["localNetworkAccessRequestPolicy"] = serde_json::json!("Allow");
        for event in [
            security_event("localNetworkAccessRequestPolicy", "UnknownPolicy"),
            missing,
            invalid_legacy,
        ] {
            parse_message::<Message<CdpEventMessage>>(&event.to_string())
                .expect_err("invalid policy must stay an error");
        }
    }

    #[test]
    fn should_leave_successful_messages_and_unrelated_security_objects_unchanged() {
        use chromiumoxide_cdp::cdp::browser_protocol::network::ClientSecurityState;
        use chromiumoxide_cdp::cdp::events::{CdpEvent, CdpEventMessage};
        use chromiumoxide_types::Message;
        let mut event = security_event("localNetworkAccessRequestPolicy", "PermissionWarn");
        let parsed: serde_json::Value = parse_message(&event.to_string()).expect("untyped JSON");
        assert_eq!(parsed, event);
        parse_message::<ClientSecurityState>(&event["params"]["clientSecurityState"].to_string())
            .expect_err("standalone state is outside the event compatibility path");
        event["method"] = serde_json::json!("Other.example");
        let Message::Event(parsed) =
            parse_message::<Message<CdpEventMessage>>(&event.to_string()).expect("unknown event")
        else {
            panic!("expected an event");
        };
        assert_eq!(parsed.method, "Other.example");
        assert_eq!(parsed.params, CdpEvent::Other(event["params"].clone()));
    }

    #[test]
    fn should_not_alias_a_failed_event_with_a_different_method() {
        use chromiumoxide_cdp::cdp::browser_protocol::network::ClientSecurityState;
        #[derive(Debug, serde::Deserialize)]
        struct OtherParams {
            #[serde(rename = "clientSecurityState")]
            _state: ClientSecurityState,
        }
        #[derive(Debug, serde::Deserialize)]
        struct OtherEvent {
            #[serde(rename = "params")]
            _params: OtherParams,
        }
        let mut event = security_event("localNetworkAccessRequestPolicy", "Allow");
        event["method"] = serde_json::json!("Other.example");
        parse_message::<OtherEvent>(&event.to_string()).expect_err("another method must retain its parse failure");
    }

    fn duplicated_event_fields(field: &str) -> Vec<String> {
        let event = security_event(field, "Allow");
        let text = event.to_string();
        let state = event["params"]["clientSecurityState"].to_string();
        vec![
            text.replace(
                r#""sessionId":"probe-session""#,
                r#""sessionId":"first","sessionId":"probe-session""#,
            ),
            text.replace(
                r#""requestId":"probe-request""#,
                r#""requestId":"first","requestId":"probe-request""#,
            ),
            text.replace(
                r#""requestId":"probe-request""#,
                r#""requestId":"first","request\u0049d":"probe-request""#,
            ),
            text.replace(
                &format!(r#""clientSecurityState":{state}"#),
                &format!(r#""clientSecurityState":{state},"clientSecurityState":{state}"#),
            ),
            text.replace(
                r#""initiatorIsSecureContext":true"#,
                r#""initiatorIsSecureContext":false,"initiatorIsSecureContext":true"#,
            ),
            text.replace(
                &format!(r#""{field}":"Allow""#),
                &format!(r#""{field}":"PermissionBlock","{field}":"Allow""#),
            ),
        ]
    }

    #[test]
    fn should_keep_known_duplicate_fields_rejected_when_aliasing_modern_policy() {
        use chromiumoxide_cdp::cdp::events::CdpEventMessage;
        use chromiumoxide_types::Message;
        let modern = duplicated_event_fields("localNetworkAccessRequestPolicy");
        let legacy = duplicated_event_fields("privateNetworkRequestPolicy");
        assert_eq!(modern.len(), 6);
        assert_eq!(legacy.len(), 6);
        for (case, (modern, legacy)) in modern.iter().zip(&legacy).enumerate() {
            let error = serde_json::from_str::<CdpEventMessage>(legacy).expect_err("legacy duplicate must fail");
            assert!(error.to_string().contains("duplicate field"), "case {case}: {error}");
            parse_message::<Message<CdpEventMessage>>(legacy).expect_err("legacy duplicate must remain refused");
            let original =
                serde_json::from_str::<Message<CdpEventMessage>>(modern).expect_err("unmodified modern message fails");
            let refused = parse_message::<Message<CdpEventMessage>>(modern)
                .expect_err("compatibility must not collapse duplicate fields");
            assert_eq!(
                refused.to_string(),
                original.to_string(),
                "case {case}: keep the original error"
            );
        }
    }

    #[test]
    fn should_reject_nested_metadata_duplicates_in_policy_compatibility() {
        use chromiumoxide_cdp::cdp::events::CdpEventMessage;
        use chromiumoxide_types::Message;
        let text = security_event("localNetworkAccessRequestPolicy", "Allow").to_string();
        let cases = [
            r#""headers":{"X-Probe":"first","X-Probe":"value"}"#,
            r#""headers":{"X-Meta":{"key":1,"key":2},"X-Probe":"value"}"#,
            r#""headers":{"X-Meta":[{"key":1,"k\u0065y":2}],"X-Probe":"value"}"#,
        ];
        for (case, headers) in cases.into_iter().enumerate() {
            let text = text.replace(r#""headers":{"X-Probe":"value"}"#, headers);
            serde_json::from_str::<Message<CdpEventMessage>>(&text).expect_err("modern field needs compatibility");
            assert!(
                parse_message::<Message<CdpEventMessage>>(&text).is_err(),
                "case {case}: compatibility must reject duplicate metadata"
            );
        }
    }

    #[test]
    fn should_preserve_every_json_atom_in_duplicate_free_metadata() {
        use chromiumoxide_cdp::cdp::events::{CdpEvent, CdpEventMessage};
        use chromiumoxide_types::Message;
        let mut event = security_event("localNetworkAccessRequestPolicy", "Allow");
        let headers = serde_json::json!({"X-Meta": [null, true, false, -1, u64::MAX, 0.5, "text", {"child": []}]});
        event["params"]["headers"] = headers.clone();
        let Message::Event(parsed) =
            parse_message::<Message<CdpEventMessage>>(&event.to_string()).expect("valid atoms")
        else {
            panic!("expected an event");
        };
        let CdpEvent::NetworkRequestWillBeSentExtraInfo(parsed) = parsed.params else {
            panic!("expected extra info");
        };
        assert_eq!(serde_json::to_value(parsed.headers).expect("headers"), headers);
    }

    #[test]
    fn should_apply_surrogate_repair_before_modern_network_policy_compatibility() {
        use chromiumoxide_cdp::cdp::browser_protocol::network::PrivateNetworkRequestPolicy;
        let text = security_event("localNetworkAccessRequestPolicy", "PermissionBlock")
            .to_string()
            .replace(r#""value""#, r#""\ud83d""#);
        assert_security_event(&text, PrivateNetworkRequestPolicy::PermissionBlock, "\u{fffd}");
    }
}

#[cfg(test)]
mod header_tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use async_tungstenite::tungstenite::http::{HeaderMap, HeaderValue, header::AUTHORIZATION};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use async_tungstenite::tungstenite::handshake::derive_accept_key;

    use super::tls_tests::{trusting_the_test_ca, wss_server};
    use super::{ConnectHeaders, connect, open_websocket};
    use crate::browser::Browser;
    use crate::error::CdpError;
    use crate::handler::HandlerConfig;

    const SECRET: &str = "Bearer s3cr3t-token";
    const WAIT: Duration = Duration::from_secs(30);

    fn secret_headers() -> HeaderMap {
        HeaderMap::from_iter([(AUTHORIZATION, HeaderValue::from_static(SECRET))])
    }

    /// Accept one client, return its request head and answer with `response`.
    async fn answer_one(listener: TcpListener, response: String) -> String {
        let (mut stream, _) = listener.accept().await.expect("client");
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.expect("request byte"));
        }
        stream.write_all(response.as_bytes()).await.expect("response");
        String::from_utf8(head).expect("an ASCII request")
    }

    async fn listener() -> (TcpListener, std::net::SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("listener address");
        (listener, address)
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_with_the_headers() {
        let (first, first_address) = listener().await;
        let (other, other_address) = listener().await;
        let redirect = format!("HTTP/1.1 302 Found\r\nLocation: ws://{other_address}/\r\nContent-Length: 0\r\n\r\n");
        let server = tokio::spawn(answer_one(first, redirect));

        let headers = ConnectHeaders::new(secret_headers());
        let refused = tokio::time::timeout(WAIT, open_websocket(&format!("ws://{first_address}/"), &headers, None))
            .await
            .expect("the handshake must end");

        assert!(refused.is_err(), "a redirect must end the handshake");
        let request = server.await.expect("server");
        assert!(request.contains(&format!("authorization: {SECRET}\r\n")), "{request}");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), other.accept())
                .await
                .is_err(),
            "the address of the redirect must get no connection"
        );
    }

    #[tokio::test]
    async fn headers_are_refused_for_an_http_address() {
        let (server, address) = listener().await;

        let refused =
            Browser::connect_with_headers(format!("http://{address}"), HandlerConfig::default(), secret_headers())
                .await;

        let error = refused
            .map(drop)
            .expect_err("an http address with headers must be refused");
        assert!(!error.to_string().contains("s3cr3t"), "{error}");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), server.accept())
                .await
                .is_err(),
            "no request may leave"
        );
    }

    /// Answer one handshake with the text that `answer` makes of the right accept key.
    async fn handshake_answered_with(answer: fn(&str) -> String) -> Result<(), CdpError> {
        let (server, address) = listener().await;
        let server = tokio::spawn(async move {
            let (mut stream, _) = server.accept().await.expect("client");
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.expect("request byte"));
            }
            let head = String::from_utf8(head).expect("an ASCII request");
            let key = head
                .lines()
                .find_map(|line| line.strip_prefix("Sec-WebSocket-Key: "))
                .expect("a key");
            let response = answer(&derive_accept_key(key.as_bytes()));
            // The client may hang up before a long response is written out.
            let _ = stream.write_all(response.as_bytes()).await;
        });
        let headers = ConnectHeaders::new(secret_headers());
        let url = format!("ws://{address}/");
        let outcome = tokio::time::timeout(WAIT, open_websocket(&url, &headers, None))
            .await
            .expect("the handshake must end");
        server.await.expect("server");
        outcome.map(drop)
    }

    fn switching(upgrade: &str, connection: &str, accept: &str, extra: &str) -> String {
        format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: {upgrade}\r\nConnection: {connection}\r\n\
             Sec-WebSocket-Accept: {accept}\r\n{extra}\r\n"
        )
    }

    #[tokio::test]
    async fn the_handshake_with_headers_accepts_only_a_valid_upgrade() {
        // The control: the refusals below differ from this answer in one thing each.
        handshake_answered_with(|accept| switching("websocket", "Upgrade", accept, ""))
            .await
            .expect("a valid upgrade");

        let refused: [(fn(&str) -> String, &str); 7] = [
            (|_| switching("websocket", "Upgrade", "wrong", ""), "Accept"),
            (|accept| switching("h2c", "Upgrade", accept, ""), "Upgrade"),
            (|accept| switching("websocket", "close", accept, ""), "Connection"),
            (
                |accept| switching("websocket", "Upgrade", accept, "Sec-WebSocket-Protocol: x\r\n"),
                "SubProtocol",
            ),
            (
                |accept| switching("websocket", "Upgrade", accept, "Sec-WebSocket-Extensions: x\r\n"),
                "sec-websocket-extensions",
            ),
            (|_| "HTTP/1.1 101 Switching".to_owned(), "HandshakeIncomplete"),
            (
                |_| format!("HTTP/1.1 101 Switching Protocols\r\nX-Long: {}", "a".repeat(32 * 1024)),
                "AttackAttempt",
            ),
        ];
        for (answer, expected) in refused {
            let error = handshake_answered_with(answer).await.expect_err(expected);
            let shown = format!("{error:?}");
            assert!(shown.contains(expected), "expected {expected}, got {shown}");
        }
    }

    /// A `log` sink installed without `tracing`, which keeps every record.
    struct Recorder(Mutex<String>);

    impl log::Log for Recorder {
        fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &log::Record<'_>) {
            let mut records = self.0.lock().expect("records");
            records.push_str(&format!("{}\n", record.args()));
        }

        fn flush(&self) {}
    }

    static RECORDER: Recorder = Recorder(Mutex::new(String::new()));

    #[tokio::test]
    async fn a_direct_log_sink_gets_no_header_value() {
        log::set_logger(&RECORDER).expect("no other logger in this test binary");
        log::set_max_level(log::LevelFilter::Trace);
        let refusal = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n";

        // The control: the handshake of tungstenite reaches this sink, request and all.
        let (plain, plain_address) = listener().await;
        let plain = tokio::spawn(answer_one(plain, refusal.to_owned()));
        let url = format!("ws://{plain_address}/");
        assert!(open_websocket(&url, &ConnectHeaders::default(), None).await.is_err());
        plain.await.expect("server");
        assert!(RECORDER.0.lock().expect("records").contains("Request: "));

        let (server, address) = listener().await;
        let server = tokio::spawn(answer_one(server, refusal.to_owned()));
        let headers = ConnectHeaders::new(secret_headers());
        let url = format!("ws://{address}/");
        let refused = tokio::time::timeout(WAIT, open_websocket(&url, &headers, None))
            .await
            .expect("the handshake must end");

        assert!(refused.is_err(), "a refused handshake must fail");
        assert!(server.await.expect("server").contains(SECRET));
        assert!(!RECORDER.0.lock().expect("records").contains("s3cr3t"));

        // Over TLS, neither a header value nor a token in the URL reaches the sink.
        for (headers, expected) in [(headers, Some(SECRET)), (ConnectHeaders::default(), None)] {
            let (url, server) = wss_server().await;
            let url = format!("{url}?token=s3cr3t-query");
            let connecting = connect(&url, &headers, None, Some(trusting_the_test_ca()));
            tokio::time::timeout(WAIT, connecting)
                .await
                .expect("the handshake must end")
                .expect("a wss handshake");
            let authorization = server.await.expect("server task").expect("server");
            assert_eq!(authorization.as_deref(), expected);
            assert!(!RECORDER.0.lock().expect("records").contains("s3cr3t"));
        }
    }

    #[test]
    fn debug_prints_the_header_names_only() {
        let printed = format!("{:?}", ConnectHeaders::new(secret_headers()));

        assert_eq!(printed, r#"{"authorization"}"#);
    }
}

#[cfg(test)]
mod tls_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    use async_tungstenite::tungstenite::http::{HeaderMap, HeaderValue, header::AUTHORIZATION};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig, crypto::aws_lc_rs};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    use super::{ConnectHeaders, connect, open_websocket};

    const SECRET: &str = "Bearer s3cr3t-token";
    const WAIT: Duration = Duration::from_secs(30);

    // A throwaway CA and a certificate for `127.0.0.1` that it signed. The key of the CA was
    // discarded, and no trust store holds the CA.
    const CA: &[u8] = include_bytes!("test_tls/ca.der");
    const CERT: &[u8] = include_bytes!("test_tls/server.der");
    const KEY: &[u8] = include_bytes!("test_tls/server-key.der");

    /// A `wss` server for one client. It returns the `authorization` header of the handshake, or
    /// the error of a TLS handshake that failed.
    pub(super) async fn wss_server() -> (String, JoinHandle<std::io::Result<Option<String>>>) {
        let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(CERT)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY)),
            )
            .expect("server config");
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let url = format!("wss://{}/", listener.local_addr().expect("listener address"));
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            let stream = acceptor.accept(stream).await?;
            let mut authorization = None;
            #[allow(clippy::result_large_err, reason = "the callback signature of tungstenite")]
            let record = |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
                authorization = request
                    .headers()
                    .get(AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                Ok(response)
            };
            async_tungstenite::tokio::accept_hdr_async(stream, record)
                .await
                .map_err(std::io::Error::other)?;
            Ok(authorization)
        });
        (url, server)
    }

    pub(super) fn trusting_the_test_ca() -> TlsConnector {
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(CA)).expect("the test CA");
        let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        TlsConnector::from(Arc::new(config))
    }

    fn secret_headers() -> ConnectHeaders {
        ConnectHeaders::new(HeaderMap::from_iter([(
            AUTHORIZATION,
            HeaderValue::from_static(SECRET),
        )]))
    }

    #[tokio::test]
    async fn should_reach_a_trusted_endpoint_over_tls_with_and_without_headers() {
        for (headers, expected) in [(secret_headers(), Some(SECRET)), (ConnectHeaders::default(), None)] {
            let (url, server) = wss_server().await;

            let connecting = connect(&url, &headers, None, Some(trusting_the_test_ca()));
            tokio::time::timeout(WAIT, connecting)
                .await
                .expect("the handshake must end")
                .expect("a wss handshake");

            let authorization = server.await.expect("server task").expect("server");
            assert_eq!(authorization.as_deref(), expected);
        }
    }

    #[tokio::test]
    async fn should_refuse_a_certificate_that_the_platform_does_not_trust() {
        for headers in [secret_headers(), ConnectHeaders::default()] {
            let (url, server) = wss_server().await;

            let refused = tokio::time::timeout(WAIT, open_websocket(&url, &headers, None))
                .await
                .expect("the handshake must end");

            let error = refused.map(drop).expect_err("an untrusted certificate must be refused");
            assert!(error.to_string().contains("invalid peer certificate"), "{error}");
            assert!(!format!("{error:?}").contains("s3cr3t"), "{error:?}");
            assert!(
                server.await.expect("server task").is_err(),
                "the TLS handshake must fail"
            );
        }
    }

    #[tokio::test]
    async fn should_refuse_a_trusted_certificate_of_another_host() {
        for headers in [secret_headers(), ConnectHeaders::default()] {
            let (url, server) = wss_server().await;
            let url = url.replace("127.0.0.1", "localhost");

            let connecting = connect(&url, &headers, None, Some(trusting_the_test_ca()));
            let refused = tokio::time::timeout(WAIT, connecting)
                .await
                .expect("the handshake must end");

            let error = refused.map(drop).expect_err("another host name must be refused");
            assert!(error.to_string().contains("invalid peer certificate"), "{error}");
            assert!(
                server.await.expect("server task").is_err(),
                "the TLS handshake must fail"
            );
        }
    }

    #[tokio::test]
    async fn should_not_send_the_headers_in_cleartext_without_a_tls_client() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let url = format!("wss://{}/", listener.local_addr().expect("listener address"));

        let refused = connect(&url, &secret_headers(), None, None).await;

        let error = refused.map(drop).expect_err("wss needs a TLS client");
        assert!(format!("{error:?}").contains("TlsFeatureNotEnabled"), "{error:?}");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), listener.accept())
                .await
                .is_err(),
            "no connection may be opened"
        );
    }
}
