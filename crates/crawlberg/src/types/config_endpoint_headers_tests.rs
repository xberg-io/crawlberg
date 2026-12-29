//! Validation of `browser.endpoint_headers`.

use super::*;

fn with_endpoint_headers(endpoint: Option<&str>, headers: &[&str]) -> CrawlConfig {
    CrawlConfig {
        browser: BrowserConfig {
            endpoint: endpoint.map(str::to_owned),
            endpoint_headers: headers.iter().map(|line| (*line).to_owned()).collect(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn validate_accepts_browser_endpoint_headers() {
    let headers = ["Authorization: Bearer token", "X-Api-Key:key"];

    with_endpoint_headers(Some("ws://localhost:9222"), &headers)
        .validate()
        .expect("valid headers must be accepted");
}

#[test]
fn validate_rejects_bad_browser_endpoint_headers_without_naming_a_value() {
    let cases: [(&[&str], &str); 9] = [
        (&["Bearer s3cr3t"], "not a `Name: value` line"),
        (&["bad name s3cr3t: v"], "not a valid HTTP header name"),
        (&["Authorization : s3cr3t"], "not a valid HTTP header name"),
        (
            &["Authorization: s3cr3t\r\nX-Injected: 1"],
            "a value that HTTP does not allow",
        ),
        (&["Authorization: s3cr3t\u{e9}"], "a value that HTTP does not allow"),
        (&["Host: s3cr3t"], "must not set host"),
        (&["Sec-WebSocket-s3cr3t: v"], "must not set a Sec-WebSocket-* header"),
        (&["Content-Length: s3cr3t"], "must not set content-length"),
        (
            &["Authorization: s3cr3t", "authorization: s3cr3t"],
            "endpoint_headers[1] names a header",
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
    let message = with_endpoint_headers(None, &["Authorization: Bearer token"])
        .validate()
        .expect_err("headers with no endpoint must be refused")
        .to_string();

    assert!(message.contains("needs browser.endpoint"), "got: {message}");
}

#[test]
fn a_malformed_endpoint_headers_value_is_not_quoted_back() {
    for input in [
        r#"{"endpoint_headers":"Authorization: Bearer s3cr3t"}"#,
        r#"{"endpoint_headers":{"Authorization":"Bearer s3cr3t"}}"#,
        r#"{"endpoint_headers":["X-Ok: v",{"s3cr3t":1}]}"#,
    ] {
        let message = serde_json::from_str::<BrowserConfig>(input)
            .expect_err("only a list of strings is accepted")
            .to_string();
        assert!(message.contains("must be a list of"), "got: {message}");
        assert!(!message.contains("s3cr3t"), "the error printed a secret: {message}");
    }

    let parsed: BrowserConfig = serde_json::from_str(r#"{"endpoint_headers":["X-Ok: v"]}"#).expect("a list");
    assert_eq!(parsed.endpoint_headers, ["X-Ok: v"]);
}
