//! `browser.endpoint_headers` reach the handshake of every connection to the endpoint, do not
//! follow a redirect and are not logged. A fake CDP server stands in for Chrome.

#![cfg(feature = "browser-chromiumoxide")]

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use async_tungstenite::tokio::accept_hdr_async;
use async_tungstenite::tungstenite::Message;
use async_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use crawlberg::{BrowserPool, BrowserPoolConfig};
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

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
    let headers = (!token.is_empty()).then(|| HashMap::from([("Authorization".to_owned(), format!("Bearer {token}"))]));
    BrowserPool::new(BrowserPoolConfig {
        browser_endpoint: Some(format!("ws://{address}/devtools/browser/fake")),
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
async fn serve_cdp(stream: TcpStream, seen: Arc<Mutex<Vec<Option<String>>>>) {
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
