//! `browser.endpoint_headers` reach the handshake of every connection to the endpoint, do not
//! follow a redirect and are not logged, and a `wss` endpoint is reached over verified TLS. A fake
//! server stands in for Chrome.

#![cfg(feature = "browser-chromiumoxide")]

use std::io;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use async_tungstenite::tokio::accept_hdr_async;
use async_tungstenite::tungstenite::Message;
use async_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use crawlberg::{
    BrowserBackend, BrowserConfig, BrowserMode, BrowserPool, BrowserPoolConfig, CrawlConfig, PageAction, create_engine,
    interact, scrape,
};
use futures::StreamExt;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

const WAIT: Duration = Duration::from_secs(30);

static LOGS: Mutex<Vec<u8>> = Mutex::new(Vec::new());

struct CaptureLogs;

impl io::Write for CaptureLogs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        LOGS.lock().expect("log buffer").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Collect every trace record, the `log` records of the WebSocket crates included.
fn capture_logs() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(|| CaptureLogs)
            .init();
    });
}

fn logs() -> String {
    String::from_utf8_lossy(&LOGS.lock().expect("log buffer")).into_owned()
}

fn pool(address: std::net::SocketAddr, token: &str) -> Arc<BrowserPool> {
    pool_at(format!("ws://{address}/devtools/browser/fake"), token)
}

fn pool_at(endpoint: String, token: &str) -> Arc<BrowserPool> {
    let headers = (!token.is_empty())
        .then(|| format!("Authorization: Bearer {token}"))
        .into_iter()
        .collect();
    BrowserPool::new(BrowserPoolConfig {
        browser_endpoint: Some(endpoint),
        endpoint_headers: headers,
        launch_timeout: Duration::from_secs(10),
        ..BrowserPoolConfig::default()
    })
}

async fn listener() -> (TcpListener, std::net::SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("listener address");
    (listener, address)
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

/// Answer every command of one CDP client with a result that lists no target.
#[allow(clippy::result_large_err, reason = "the callback signature of tungstenite")]
async fn serve_cdp<S>(stream: S, seen: Arc<Mutex<Vec<Option<String>>>>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let record = |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
        let authorization = request
            .headers()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        seen.lock().expect("handshakes").push(authorization);
        Ok(response)
    };
    let mut socket = accept_hdr_async(stream, record).await.expect("handshake");
    while let Some(Ok(Message::Text(text))) = socket.next().await {
        let command: serde_json::Value = serde_json::from_str(&text).expect("a CDP command");
        let mut reply = serde_json::json!({ "id": command["id"], "result": { "targetInfos": [] } });
        if let Some(session) = command.get("sessionId") {
            reply["sessionId"] = session.clone();
        }
        if socket.send(Message::Text(reply.to_string().into())).await.is_err() {
            break;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_connection_to_the_endpoint_sends_the_headers() {
    capture_logs();
    let (server, address) = listener().await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = server.accept().await {
            tokio::spawn(serve_cdp(stream, Arc::clone(&recorded)));
        }
    });

    let pool = pool(address, "s3cr3t-every-connection");
    tokio::time::timeout(WAIT, pool.warm())
        .await
        .expect("warm must end")
        .expect("the fake browser must be accepted");

    let seen = seen.lock().expect("handshakes").clone();
    let expected = Some("Bearer s3cr3t-every-connection".to_owned());
    assert_eq!(
        seen,
        [expected.clone(), expected],
        "the connection of the driver and that of the child-target controller"
    );
    assert!(!logs().contains("s3cr3t-every-connection"), "the token was logged");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redirect_and_the_logs_get_no_header() {
    capture_logs();
    // The control: a handshake without headers is logged, so an absent token means something.
    let (plain, plain_address) = listener().await;
    let refusal = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_owned();
    let plain = tokio::spawn(answer_one(plain, refusal));
    let refused = tokio::time::timeout(WAIT, pool(plain_address, "").warm())
        .await
        .expect("warm must end");
    assert!(refused.is_err(), "a refused handshake must fail");
    plain.await.expect("server");
    assert!(logs().contains("Client handshake initiated"), "no log was captured");

    let (first, first_address) = listener().await;
    let (other, other_address) = listener().await;
    let redirect = format!("HTTP/1.1 302 Found\r\nLocation: ws://{other_address}/\r\nContent-Length: 0\r\n\r\n");
    let first = tokio::spawn(answer_one(first, redirect));

    let error = tokio::time::timeout(WAIT, pool(first_address, "s3cr3t-redirect").warm())
        .await
        .expect("warm must end")
        .expect_err("a redirect must fail the connect");

    let request = first.await.expect("server");
    assert!(
        request.contains("authorization: Bearer s3cr3t-redirect\r\n"),
        "{request}"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), other.accept())
            .await
            .is_err(),
        "the address of the redirect must get no connection"
    );
    assert!(!error.to_string().contains("s3cr3t-redirect"), "{error}");
    assert!(!logs().contains("s3cr3t-redirect"), "the token was logged");
}

/// A server certificate for `127.0.0.1`, not a CA's, that an authority no trust store holds
/// signed. It is the test material of the vendored driver.
fn test_acceptor() -> TlsAcceptor {
    // ~keep ring is deprecated only for lacking post-quantum algorithms; this dev-dependency enables no other.
    #[allow(deprecated)]
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let certificate = CertificateDer::from(
        include_bytes!("../../../vendor/crawlberg-chromiumoxide/src/test_tls/server.der").to_vec(),
    );
    let key = PrivatePkcs8KeyDer::from(
        include_bytes!("../../../vendor/crawlberg-chromiumoxide/src/test_tls/server-key.der").to_vec(),
    );
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(vec![certificate], PrivateKeyDer::Pkcs8(key))
        .expect("TLS server config");
    TlsAcceptor::from(Arc::new(config))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wss_endpoint_with_an_untrusted_certificate_is_refused() {
    let (server, address) = listener().await;
    let acceptor = test_acceptor();
    let server = tokio::spawn(async move {
        let (stream, _) = server.accept().await.expect("client");
        acceptor.accept(stream).await.map(drop)
    });

    let pool = pool_at(format!("wss://{address}/devtools/browser/fake"), "s3cr3t-untrusted");
    let error = tokio::time::timeout(WAIT, pool.warm())
        .await
        .expect("warm must end")
        .expect_err("an untrusted certificate must fail the connect");

    assert!(error.to_string().contains("invalid peer certificate"), "{error}");
    assert!(!error.to_string().contains("s3cr3t-untrusted"), "{error}");
    let tls = tokio::time::timeout(WAIT, server)
        .await
        .expect("the endpoint must be called")
        .expect("server");
    assert!(tls.is_err(), "no request may follow a refused certificate");
}

/// The platform verifier reads its roots from `SSL_CERT_FILE` on Unix other than Apple's, so the
/// test runs itself again with that variable naming the test authority.
#[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
#[tokio::test(flavor = "multi_thread")]
async fn a_wss_endpoint_with_a_trusted_certificate_gets_the_headers() {
    use base64::Engine as _;

    const CHILD: &str = "CRAWLBERG_TEST_TRUSTED_WSS";
    if std::env::var_os(CHILD).is_none() {
        let authority = base64::engine::general_purpose::STANDARD.encode(include_bytes!(
            "../../../vendor/crawlberg-chromiumoxide/src/test_tls/ca.der"
        ));
        let lines: Vec<&str> = authority
            .as_bytes()
            .chunks(64)
            .map(|line| std::str::from_utf8(line).expect("base64 is ASCII"))
            .collect();
        let roots = tempfile::NamedTempFile::new().expect("root file");
        std::fs::write(
            roots.path(),
            format!(
                "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
                lines.join("\n")
            ),
        )
        .expect("write the root file");
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", "a_wss_endpoint_with_a_trusted_certificate_gets_the_headers"])
            .env(CHILD, "1")
            .env("SSL_CERT_FILE", roots.path())
            .env_remove("SSL_CERT_DIR")
            .output()
            .expect("run the test again");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let (server, address) = listener().await;
    let acceptor = test_acceptor();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = server.accept().await {
            let acceptor = acceptor.clone();
            let recorded = Arc::clone(&recorded);
            tokio::spawn(async move {
                let stream = acceptor.accept(stream).await.expect("TLS handshake");
                serve_cdp(stream, recorded).await;
            });
        }
    });

    let pool = pool_at(format!("wss://{address}/devtools/browser/fake"), "s3cr3t-trusted");
    tokio::time::timeout(WAIT, pool.warm())
        .await
        .expect("warm must end")
        .expect("a trusted wss endpoint must be accepted");

    let seen = seen.lock().expect("handshakes").clone();
    let expected = Some("Bearer s3cr3t-trusted".to_owned());
    assert_eq!(
        seen,
        [expected.clone(), expected],
        "the connection of the driver and that of the child-target controller"
    );
}

async fn page_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("<html><body></body></html>", "text/html"))
        .mount(&server)
        .await;
    server
}

/// A config that renders through `address` with no browser pool: an engine makes no pool of
/// its own for a named `browser_profile`, so the fetch connects by itself.
fn unpooled_config(address: std::net::SocketAddr, token: &str) -> CrawlConfig {
    CrawlConfig {
        browser: BrowserConfig {
            backend: BrowserBackend::Chromiumoxide,
            mode: BrowserMode::Always,
            endpoint: Some(format!("ws://{address}/devtools/browser/fake")),
            endpoint_headers: vec![format!("Authorization: Bearer {token}")],
            ..BrowserConfig::default()
        },
        browser_profile: Some("endpoint-headers".to_owned()),
        ..CrawlConfig::builder().allow_private_networks(true).build()
    }
}

/// An endpoint that records the head of the first handshake and refuses it.
async fn refusing_endpoint() -> (std::net::SocketAddr, tokio::task::JoinHandle<String>) {
    let (server, address) = listener().await;
    let refusal = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_owned();
    (address, tokio::spawn(answer_one(server, refusal)))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_one_shot_fetch_sends_the_headers() {
    let (address, handshake) = refusing_endpoint().await;
    let engine = create_engine(Some(unpooled_config(address, "s3cr3t-one-shot"))).expect("engine");
    let page = page_server().await;

    let outcome = tokio::time::timeout(WAIT, scrape(&engine, &page.uri()))
        .await
        .expect("scrape must end");

    assert!(outcome.is_err(), "a refused handshake must fail the fetch");
    let request = tokio::time::timeout(WAIT, handshake)
        .await
        .expect("the endpoint must be called")
        .expect("server");
    assert!(
        request.contains("authorization: Bearer s3cr3t-one-shot\r\n"),
        "{request}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn interact_sends_the_headers() {
    let (address, handshake) = refusing_endpoint().await;
    let engine = create_engine(Some(unpooled_config(address, "s3cr3t-interact"))).expect("engine");
    let page = page_server().await;

    let outcome = tokio::time::timeout(WAIT, interact(&engine, &page.uri(), vec![PageAction::Scrape]))
        .await
        .expect("interact must end");

    assert!(outcome.is_err(), "a refused handshake must fail the interaction");
    let request = tokio::time::timeout(WAIT, handshake)
        .await
        .expect("the endpoint must be called")
        .expect("server");
    assert!(
        request.contains("authorization: Bearer s3cr3t-interact\r\n"),
        "{request}"
    );
}
