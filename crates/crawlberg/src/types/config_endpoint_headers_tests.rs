//! Validation of `browser.endpoint_headers`.

use super::*;

fn with_endpoint_headers(endpoint: Option<&str>, headers: &[(&str, &str)]) -> CrawlConfig {
    CrawlConfig {
        browser: BrowserConfig {
            endpoint: endpoint.map(str::to_owned),
            endpoint_headers: Some(
                headers
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect(),
            ),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn validate_accepts_browser_endpoint_headers() {
    let headers = [("Authorization", "Bearer token"), ("X-Api-Key", "key")];

    with_endpoint_headers(Some("ws://localhost:9222"), &headers)
        .validate()
        .expect("valid headers must be accepted");
}

#[test]
fn validate_rejects_bad_browser_endpoint_headers_without_naming_a_value() {
    let cases: [(&[(&str, &str)], &str); 7] = [
        (&[("bad name s3cr3t", "v")], "not a valid HTTP header name"),
        (
            &[("Authorization", "s3cr3t\r\nX-Injected: 1")],
            "a value of authorization",
        ),
        (&[("Authorization", "s3cr3t\u{e9}")], "a value of authorization"),
        (&[("Host", "s3cr3t")], "must not set host"),
        (&[("Sec-WebSocket-Key", "s3cr3t")], "must not set sec-websocket-key"),
        (&[("Content-Length", "s3cr3t")], "must not set content-length"),
        (
            &[("Authorization", "s3cr3t"), ("authorization", "s3cr3t")],
            "more than once",
        ),
    ];
    for (headers, reason) in cases {
        let message = with_endpoint_headers(Some("ws://localhost:9222"), headers)
            .validate()
            .expect_err("the headers must be refused")
            .to_string();
        assert!(message.contains(reason), "expected {reason:?}, got: {message}");
        assert!(!message.contains("s3cr3t"), "the error printed a secret: {message}");
    }
}

#[test]
fn validate_rejects_browser_endpoint_headers_without_an_endpoint() {
    let message = with_endpoint_headers(None, &[("Authorization", "Bearer token")])
        .validate()
        .expect_err("headers with no endpoint must be refused")
        .to_string();

    assert!(message.contains("needs browser.endpoint"), "got: {message}");
}
