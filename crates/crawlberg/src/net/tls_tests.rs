//! The Android certificate set-up, run on the host.

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::{self, ServerConfig};
use webpki_root_certs::TLS_SERVER_ROOT_CERTS;

use super::*;

const AUTHORITY: &[u8] = include_bytes!("../../../../vendor/crawlberg-chromiumoxide/src/test_tls/ca.der");
const SERVER: &[u8] = include_bytes!("../../../../vendor/crawlberg-chromiumoxide/src/test_tls/server.der");
const SERVER_KEY: &[u8] = include_bytes!("../../../../vendor/crawlberg-chromiumoxide/src/test_tls/server-key.der");

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// A server with a certificate that `AUTHORITY` signed, answering every request with an empty 200.
async fn server() -> SocketAddr {
    let config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("default protocol versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(SERVER.to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(SERVER_KEY.to_vec())),
        )
        .expect("server config");
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("local address");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut stream) = acceptor.accept(stream).await else {
                    return;
                };
                let mut request = [0u8; 4096];
                if stream.read(&mut request).await.is_ok() {
                    let response = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                    let _ = stream.write_all(response).await;
                    let _ = stream.shutdown().await;
                }
            });
        }
    });
    address
}

async fn get_trusting<R: AsRef<[u8]>>(address: SocketAddr, roots: &[R]) -> reqwest::Result<reqwest::Response> {
    let client = trusting_only(client_builder().no_proxy(), roots)
        .build()
        .expect("client");
    client.get(format!("https://{address}/")).send().await
}

#[tokio::test]
async fn a_client_accepts_a_certificate_signed_by_a_given_root() {
    let response = get_trusting(server().await, &[AUTHORITY])
        .await
        .expect("a certificate of a trusted authority is accepted");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn a_client_with_the_bundled_roots_refuses_an_unknown_authority() {
    let error = get_trusting(server().await, TLS_SERVER_ROOT_CERTS)
        .await
        .expect_err("an unknown authority is refused");
    let rendered = format!("{error:?}");
    assert!(rendered.contains("UnknownIssuer"), "{rendered}");
}

/// The handshake of a connection that does not go through reqwest, trusting `roots`.
#[cfg(feature = "browser-chromiumoxide")]
async fn handshake(address: SocketAddr, roots: &[CertificateDer<'static>]) -> std::io::Result<()> {
    let builder = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("default protocol versions");
    let config = with_roots(builder, roots).with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1").expect("server name");
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tokio::net::TcpStream::connect(address).await?)
        .await
        .map(drop)
}

#[cfg(feature = "browser-chromiumoxide")]
#[tokio::test]
async fn a_direct_connection_trusts_the_given_roots_only() {
    let address = server().await;
    handshake(address, &[CertificateDer::from(AUTHORITY.to_vec())])
        .await
        .expect("a certificate of a trusted authority is accepted");
    let error = handshake(address, TLS_SERVER_ROOT_CERTS)
        .await
        .expect_err("an unknown authority is refused");
    assert!(error.to_string().contains("UnknownIssuer"), "{error}");
}
