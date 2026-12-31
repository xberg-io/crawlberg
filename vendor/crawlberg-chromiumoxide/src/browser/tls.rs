//! The HTTP client of the `json/version` lookup of an `http://` or `https://` browser address.

use crate::error::{CdpError, Result};

/// The client that looks up `url`.
///
/// The platform's certificate verifier panics on Android unless the application initialised it
/// through the JVM with a Kotlin class on its class path, which neither this crate nor crawlberg's
/// bindings do. With `android`, the lookup therefore never starts TLS: an `https://` address is
/// refused, a redirect is not followed and no proxy is used.
pub(crate) fn discovery_client(url: &str, android: bool) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder();
    if android {
        // ~keep Read the scheme as the client does, and let only a plain `http` address through.
        if !url::Url::parse(url).is_ok_and(|url| url.scheme() == "http") {
            return Err(CdpError::msg(
                "an https:// address is not supported on Android: the platform certificate verifier is not initialised",
            ));
        }
        builder = builder.redirect(reqwest::redirect::Policy::none()).no_proxy();
    }
    builder
        .build()
        .map_err(|error| CdpError::msg(format!("the client of the json/version lookup: {error}")))
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    /// A server that redirects every request to an `https://` address.
    async fn redirecting_server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("local address");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0u8; 4096];
                if stream.read(&mut request).await.is_ok() {
                    let response = b"HTTP/1.1 302 Found\r\nlocation: https://127.0.0.1:1/\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                    let _ = stream.write_all(response).await;
                    let _ = stream.shutdown().await;
                }
            }
        });
        format!("http://{address}/json/version")
    }

    #[test]
    fn an_https_lookup_is_refused_on_android() {
        // ~keep A scheme is case-insensitive, and the client reads `httpS` as `https`.
        for url in ["https://127.0.0.1:9222", "httpS://127.0.0.1:9222"] {
            let error = discovery_client(url, true).expect_err(url);
            assert!(error.to_string().contains("not supported on Android"), "{url}: {error}");
        }
    }

    #[test]
    fn an_https_lookup_is_allowed_elsewhere() {
        discovery_client("https://127.0.0.1:9222", false).expect("https is allowed");
    }

    #[tokio::test]
    async fn a_lookup_on_android_does_not_follow_a_redirect() {
        let url = redirecting_server().await;
        let client = discovery_client(&url, true).expect("http is allowed");
        let response = client.get(&url).send().await.expect("the redirect is the answer");
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
    }
}
