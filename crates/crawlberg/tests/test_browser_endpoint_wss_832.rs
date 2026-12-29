//! Regression coverage for xberg-io/crawlberg#832: `browser.endpoint` accepts `wss://`,
//! so `async-tungstenite` must be built with TLS (`tokio-rustls-platform-verifier`) instead
//! of failing with "URL error: TLS support not compiled in".

#![cfg(feature = "browser")]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

use async_tungstenite::tungstenite::Message as WsMessage;
use async_tungstenite::tungstenite::handshake::server::{Request as WsRequest, Response as WsResponse};
use chromiumoxide::Browser;
use futures::StreamExt as _;
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

static CERT_DER: &[u8] = include_bytes!("fixtures/self_signed/cert.der");
static KEY_DER: &[u8] = include_bytes!("fixtures/self_signed/key.der");

// ~keep `fixtures/self_signed/cert.der` carries `Basic Constraints: critical, CA:TRUE`, which
// ~keep `webpki` (under `rustls-platform-verifier` on Unix) rejects as an end-entity leaf with
// ~keep `CaUsedAsEndEntity` even when trusted via `SSL_CERT_FILE`. This static P-256 leaf cert
// ~keep (`CA:FALSE`, `EKU: serverAuth`, `SAN: IP:127.0.0.1`, valid 2026-10-01..2126-09-01) is
// ~keep signed by `fixtures/self_signed/cert.der` + `key.der`, so Test B trusts `CERT_DER` as
// ~keep the CA in `SSL_CERT_FILE` without modifying the shared fixture or shelling out to openssl.
#[cfg(all(unix, not(target_vendor = "apple")))]
#[rustfmt::skip]
static LEAF_CERT_DER: &[u8] = &[
    0x30, 0x82, 0x01, 0xb9, 0x30, 0x82, 0x01, 0x5f, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x14, 0x39,
    0xc2, 0x9e, 0x4d, 0xb0, 0x6d, 0x6a, 0x7a, 0xe5, 0x05, 0x8e, 0x6a, 0x06, 0x52, 0x80, 0x72, 0x7a,
    0xe0, 0xf7, 0x40, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x30,
    0x14, 0x31, 0x12, 0x30, 0x10, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x09, 0x31, 0x32, 0x37, 0x2e,
    0x30, 0x2e, 0x30, 0x2e, 0x31, 0x30, 0x20, 0x17, 0x0d, 0x32, 0x36, 0x31, 0x30, 0x30, 0x31, 0x30,
    0x30, 0x30, 0x30, 0x30, 0x30, 0x5a, 0x18, 0x0f, 0x32, 0x31, 0x32, 0x36, 0x30, 0x39, 0x30, 0x31,
    0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x5a, 0x30, 0x19, 0x31, 0x17, 0x30, 0x15, 0x06, 0x03, 0x55,
    0x04, 0x03, 0x0c, 0x0e, 0x31, 0x32, 0x37, 0x2e, 0x30, 0x2e, 0x30, 0x2e, 0x31, 0x2d, 0x6c, 0x65,
    0x61, 0x66, 0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06,
    0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04, 0x87, 0x67, 0x3d,
    0x76, 0x98, 0x85, 0xd7, 0x19, 0x97, 0x5c, 0xd8, 0xc3, 0xa2, 0x8b, 0x1c, 0x22, 0x44, 0xe8, 0xde,
    0x81, 0x26, 0x66, 0x30, 0xf5, 0x88, 0xce, 0x7d, 0x0e, 0x46, 0xb3, 0xfc, 0x81, 0xe4, 0xdf, 0x7e,
    0xeb, 0x76, 0x38, 0xf0, 0x08, 0x3b, 0x44, 0x73, 0xc1, 0x5d, 0x93, 0xe8, 0xe6, 0xd7, 0x01, 0x72,
    0x35, 0x6e, 0xda, 0x7c, 0x77, 0x1f, 0x5d, 0x93, 0x43, 0x74, 0x17, 0x0a, 0x64, 0xa3, 0x81, 0x87,
    0x30, 0x81, 0x84, 0x30, 0x0c, 0x06, 0x03, 0x55, 0x1d, 0x13, 0x01, 0x01, 0xff, 0x04, 0x02, 0x30,
    0x00, 0x30, 0x0e, 0x06, 0x03, 0x55, 0x1d, 0x0f, 0x01, 0x01, 0xff, 0x04, 0x04, 0x03, 0x02, 0x07,
    0x80, 0x30, 0x13, 0x06, 0x03, 0x55, 0x1d, 0x25, 0x04, 0x0c, 0x30, 0x0a, 0x06, 0x08, 0x2b, 0x06,
    0x01, 0x05, 0x05, 0x07, 0x03, 0x01, 0x30, 0x0f, 0x06, 0x03, 0x55, 0x1d, 0x11, 0x04, 0x08, 0x30,
    0x06, 0x87, 0x04, 0x7f, 0x00, 0x00, 0x01, 0x30, 0x1d, 0x06, 0x03, 0x55, 0x1d, 0x0e, 0x04, 0x16,
    0x04, 0x14, 0x57, 0x0a, 0x7c, 0x98, 0xeb, 0xf8, 0x76, 0xd6, 0xdb, 0x09, 0xec, 0x79, 0xbf, 0x98,
    0x5b, 0x59, 0xf5, 0xb7, 0xba, 0x20, 0x30, 0x1f, 0x06, 0x03, 0x55, 0x1d, 0x23, 0x04, 0x18, 0x30,
    0x16, 0x80, 0x14, 0x27, 0xa3, 0x7e, 0x76, 0xb4, 0xd4, 0x60, 0xcd, 0x77, 0x07, 0xd7, 0x88, 0x72,
    0xcb, 0x4c, 0x4e, 0xc6, 0x8b, 0x21, 0x97, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d,
    0x04, 0x03, 0x02, 0x03, 0x48, 0x00, 0x30, 0x45, 0x02, 0x21, 0x00, 0xdc, 0x6f, 0xd6, 0x10, 0xae,
    0x2c, 0xb8, 0xa6, 0x7d, 0x41, 0x9b, 0xfd, 0xc1, 0x3e, 0xdf, 0x37, 0x39, 0xea, 0xf2, 0x34, 0xf0,
    0x97, 0x44, 0xcf, 0x3c, 0x77, 0x1c, 0x46, 0xd2, 0x73, 0xd3, 0x18, 0x02, 0x20, 0x38, 0xcc, 0xcc,
    0xa8, 0x81, 0x14, 0x8c, 0x29, 0xac, 0x7f, 0xdd, 0xd0, 0x2d, 0x3d, 0x5a, 0x27, 0xce, 0x36, 0x31,
    0x2c, 0xff, 0x23, 0x59, 0xbf, 0xbd, 0x43, 0x59, 0x1a, 0xd8, 0xe1, 0x62, 0x48,
];

#[cfg(all(unix, not(target_vendor = "apple")))]
#[rustfmt::skip]
static LEAF_KEY_DER: &[u8] = &[
    0x30, 0x81, 0x87, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02,
    0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x6d, 0x30, 0x6b, 0x02,
    0x01, 0x01, 0x04, 0x20, 0xef, 0x1d, 0xe1, 0xa8, 0x29, 0xca, 0x6e, 0x60, 0x4a, 0x8d, 0x28, 0xab,
    0x48, 0x73, 0x75, 0x71, 0xfa, 0xd6, 0x02, 0x4d, 0x1d, 0x34, 0xcf, 0xa3, 0xcd, 0x74, 0x30, 0xf7,
    0x17, 0x2d, 0xce, 0xeb, 0xa1, 0x44, 0x03, 0x42, 0x00, 0x04, 0x87, 0x67, 0x3d, 0x76, 0x98, 0x85,
    0xd7, 0x19, 0x97, 0x5c, 0xd8, 0xc3, 0xa2, 0x8b, 0x1c, 0x22, 0x44, 0xe8, 0xde, 0x81, 0x26, 0x66,
    0x30, 0xf5, 0x88, 0xce, 0x7d, 0x0e, 0x46, 0xb3, 0xfc, 0x81, 0xe4, 0xdf, 0x7e, 0xeb, 0x76, 0x38,
    0xf0, 0x08, 0x3b, 0x44, 0x73, 0xc1, 0x5d, 0x93, 0xe8, 0xe6, 0xd7, 0x01, 0x72, 0x35, 0x6e, 0xda,
    0x7c, 0x77, 0x1f, 0x5d, 0x93, 0x43, 0x74, 0x17, 0x0a, 0x64,
];

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

fn install_crypto_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // ~keep ring stays the provider this crate's tests install when both ring and aws-lc-rs
        // ~keep are enabled in the test build; the deprecation only notes the lack of post-quantum
        // ~keep algorithms, and switching backends is a separate change.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

async fn serve_cdp_ws<S>(mut ws: async_tungstenite::WebSocketStream<async_tungstenite::tokio::TokioAdapter<S>>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    while let Some(Ok(message)) = ws.next().await {
        match message {
            WsMessage::Text(text) => {
                if let Ok(req) = serde_json::from_str::<serde_json::Value>(text.as_str())
                    && let Some(id) = req.get("id")
                {
                    let reply = serde_json::json!({ "id": id, "result": {} }).to_string();
                    if ws.send(WsMessage::Text(reply.into())).await.is_err() {
                        break;
                    }
                }
            }
            WsMessage::Ping(payload) => {
                if ws.send(WsMessage::Pong(payload)).await.is_err() {
                    break;
                }
            }
            WsMessage::Close(_) => break,
            _ => {}
        }
    }
}

struct TlsWsServer {
    addr: SocketAddr,
    saw_tls_client_hello: Arc<AtomicBool>,
    saw_ws_upgrade: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Drop for TlsWsServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn_tls_ws_server(cert_der: &[u8], key_der: &[u8]) -> TlsWsServer {
    install_crypto_provider();

    let cert = CertificateDer::from(cert_der.to_vec());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der.to_vec()));
    // ~keep ring is deprecated only for lacking post-quantum algorithms; this dev-dependency enables no other.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("the ring provider must support the default protocol versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .expect("the TLS server config must build");
    let acceptor = TlsAcceptor::from(Arc::new(config));

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("must bind an ephemeral port");
    let addr = listener.local_addr().expect("must read local addr");
    let saw_tls_client_hello = Arc::new(AtomicBool::new(false));
    let saw_ws_upgrade = Arc::new(AtomicBool::new(false));

    let hello_flag = Arc::clone(&saw_tls_client_hello);
    let upgrade_flag = Arc::clone(&saw_ws_upgrade);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let hello_flag = Arc::clone(&hello_flag);
            let upgrade_flag = Arc::clone(&upgrade_flag);
            tokio::spawn(async move {
                let mut first_byte = [0u8; 1];
                if let Ok(1) = stream.peek(&mut first_byte).await
                    && first_byte[0] == 0x16
                {
                    hello_flag.store(true, Ordering::SeqCst);
                }
                let Ok(tls_stream) = acceptor.accept(stream).await else {
                    return;
                };
                let Ok(ws) =
                    async_tungstenite::tokio::accept_hdr_async(tls_stream, |_req: &WsRequest, resp: WsResponse| {
                        upgrade_flag.store(true, Ordering::SeqCst);
                        Ok(resp)
                    })
                    .await
                else {
                    return;
                };
                serve_cdp_ws(ws).await;
            });
        }
    });

    TlsWsServer {
        addr,
        saw_tls_client_hello,
        saw_ws_upgrade,
        task,
    }
}

struct PlainWsServer {
    addr: SocketAddr,
    saw_ws_upgrade: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Drop for PlainWsServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn_plain_ws_server() -> PlainWsServer {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("must bind an ephemeral port");
    let addr = listener.local_addr().expect("must read local addr");
    let saw_ws_upgrade = Arc::new(AtomicBool::new(false));
    let upgrade_flag = Arc::clone(&saw_ws_upgrade);

    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let upgrade_flag = Arc::clone(&upgrade_flag);
            tokio::spawn(async move {
                let Ok(ws) =
                    async_tungstenite::tokio::accept_hdr_async(stream, |_req: &WsRequest, resp: WsResponse| {
                        upgrade_flag.store(true, Ordering::SeqCst);
                        Ok(resp)
                    })
                    .await
                else {
                    return;
                };
                serve_cdp_ws(ws).await;
            });
        }
    });

    PlainWsServer {
        addr,
        saw_ws_upgrade,
        task,
    }
}

#[tokio::test]
async fn wss_endpoint_attempts_tls_instead_of_failing_uncompiled() {
    let server = spawn_tls_ws_server(CERT_DER, KEY_DER).await;
    let endpoint = format!("wss://{}/devtools/browser/test", server.addr);

    let err = tokio::time::timeout(CONNECT_TIMEOUT, Browser::connect(endpoint))
        .await
        .expect("wss:// Browser::connect timed out")
        .expect_err("untrusted self-signed certificate must be rejected by the platform verifier");

    let rendered = format!("{err}\n{err:?}");
    assert!(
        !rendered.contains("TLS support not compiled in"),
        "wss:// connect must have TLS compiled in, got: {rendered}"
    );
    assert!(
        server.saw_tls_client_hello.load(Ordering::SeqCst),
        "TLS server must have received a TLS ClientHello (0x16), got client error: {rendered}"
    );
    assert!(
        !server.saw_ws_upgrade.load(Ordering::SeqCst),
        "untrusted self-signed certificate must not complete the WebSocket upgrade"
    );
}

#[cfg(all(unix, not(target_vendor = "apple")))]
fn der_to_pem(der: &[u8]) -> String {
    use base64::Engine as _;

    let encoded = base64::engine::general_purpose::STANDARD.encode(der);
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in encoded.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).expect("base64 output is valid UTF-8"));
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}

#[cfg(all(unix, not(target_vendor = "apple")))]
#[tokio::test]
async fn wss_endpoint_connects_when_certificate_is_trusted() {
    const CHILD_ENV: &str = "CRAWLBERG_WSS_832_CHILD";
    const TEST_NAME: &str = "wss_endpoint_connects_when_certificate_is_trusted";

    if std::env::var_os(CHILD_ENV).is_none() {
        let dir = tempfile::tempdir().expect("tempdir for trusted CA fixture");
        let cert_path = dir.path().join("ca.pem");
        std::fs::write(&cert_path, der_to_pem(CERT_DER)).expect("write CA PEM certificate");

        let exe = std::env::current_exe().expect("current test executable");
        let output = std::process::Command::new(exe)
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(CHILD_ENV, "1")
            .env("SSL_CERT_FILE", &cert_path)
            .output()
            .expect("spawn child test process with SSL_CERT_FILE");

        assert!(
            output.status.success(),
            "child wss:// connect test failed (status: {:?})\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    let server = spawn_tls_ws_server(LEAF_CERT_DER, LEAF_KEY_DER).await;
    let endpoint = format!("wss://{}/devtools/browser/test", server.addr);

    let (browser, handler) = tokio::time::timeout(CONNECT_TIMEOUT, Browser::connect(endpoint))
        .await
        .expect("trusted wss:// Browser::connect timed out")
        .expect("trusted wss:// Browser::connect must succeed when SSL_CERT_FILE trusts the CA");

    assert!(
        server.saw_tls_client_hello.load(Ordering::SeqCst),
        "TLS server must observe a TLS ClientHello from the client"
    );
    assert!(
        server.saw_ws_upgrade.load(Ordering::SeqCst),
        "TLS server must complete the WebSocket upgrade"
    );

    drop(browser);
    drop(handler);
}

#[tokio::test]
async fn ws_endpoint_plain_connect_still_works() {
    let server = spawn_plain_ws_server().await;
    let endpoint = format!("ws://{}/devtools/browser/test", server.addr);

    let (browser, handler) = tokio::time::timeout(CONNECT_TIMEOUT, Browser::connect(endpoint))
        .await
        .expect("plain ws:// Browser::connect timed out")
        .expect("plain ws:// Browser::connect must succeed");

    assert!(
        server.saw_ws_upgrade.load(Ordering::SeqCst),
        "plain WebSocket server must complete the WebSocket upgrade"
    );

    drop(browser);
    drop(handler);
}
