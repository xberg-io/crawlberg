//! `Debug` redaction for header maps and other caller secrets.
//!
//! ~keep crawlberg keeps the same list in `crawlberg::net::redact`, because this crate
//! cannot depend on crawlberg. A crawlberg test renders one header map through both and
//! requires the same text. The two constants are public only for that test, so they are
//! hidden from the docs.

use std::collections::HashMap;
use std::fmt;

/// Placeholder `Debug` prints in place of a secret.
#[doc(hidden)]
pub const REDACTED: &str = "***";

/// A denylist of response header names whose values are credentials: an `Authorization` or
/// `Proxy-Authorization` a server echoes, session cookies in either direction, the
/// `Authentication-Info` a server returns after a login, and the vendor tokens a server echoes
/// back (`X-Api-Key`, `X-Amz-Security-Token`). Names are lowercase and matched without case.
///
/// A response header outside this list prints in full. The list leaves out the challenge
/// headers `WWW-Authenticate` and `Proxy-Authenticate`, which carry no secret, the obsolete
/// `Set-Cookie2`, and any vendor token header it does not name. Request header maps do not use
/// it: they hide every value.
#[doc(hidden)]
pub const SENSITIVE_HEADERS: [&str; 7] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "x-amz-security-token",
    "authentication-info",
];

/// Whether `name` is one of [`SENSITIVE_HEADERS`], in any case.
pub(crate) fn is_sensitive_header(name: &str) -> bool {
    SENSITIVE_HEADERS
        .iter()
        .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
}

/// `Debug` view of a **request** header map: every name stays visible, every value is hidden.
///
/// ~keep Request headers are populated from caller configuration (`CrawlConfig.custom_headers`,
/// ~keep `NativeBrowserConfig.extra_headers`), whose values are hidden wholesale at the config
/// ~keep type. A caller sends an API key under whatever name the vendor asks for (`X-Api-Key`,
/// ~keep `apikey`, ...), so a name denylist cannot cover it and would contradict the config
/// ~keep type on the same data. [`RedactedHeaders`] stays for *response* headers, where
/// ~keep `content-type` and `server` are the debugging value.
pub(crate) struct RedactedValues<'a>(pub(crate) &'a HashMap<String, String>);

impl fmt::Debug for RedactedValues<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.0.keys().map(|key| (key, REDACTED))).finish()
    }
}

/// `Debug` view of a **response** header map: every name and every value print, except the
/// value of a [`SENSITIVE_HEADERS`] entry, which prints as [`REDACTED`].
///
/// ~keep Response headers come from the server, not from caller configuration, so
/// ~keep `content-type`, `server` and the rest are worth keeping. Use [`RedactedValues`] for
/// ~keep a request header map.
pub(crate) struct RedactedHeaders<'a>(pub(crate) &'a HashMap<String, String>);

impl fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.0.iter().map(|(name, value)| {
                let value = if is_sensitive_header(name) {
                    REDACTED
                } else {
                    value.as_str()
                };
                (name, value)
            }))
            .finish()
    }
}

/// Redact credentials (userinfo), query, and fragment from a URL for log output.
///
/// Keeps scheme, host, non-default port, and path so logs identify the route without
/// disclosing signed query parameters, fragments, or embedded credentials. Fails closed
/// to [`REDACTED`] when `input` does not parse as a single URL with a host.
pub(crate) fn redact_url_for_log(input: &str) -> String {
    let Ok(mut url) = url::Url::parse(input) else {
        return REDACTED.to_owned();
    };
    if url.host().is_none() || input.contains(char::is_whitespace) {
        return REDACTED.to_owned();
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

/// `text`, such as an error message, with every `scheme://` address in it passed through
/// [`redact_url_for_log`].
pub(crate) fn redact_urls_in_text(text: &str) -> String {
    let is_end = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>');
    let is_scheme = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(separator) = rest.find("://") {
        let start = rest[..separator]
            .rfind(|c| !is_scheme(c))
            .map_or(0, |at| at + rest[at..].chars().next().map_or(1, char::len_utf8));
        let end = rest[separator..].find(is_end).map_or(rest.len(), |at| separator + at);
        // ~keep Punctuation that closes the sentence or the parentheses around an address is not part of it.
        let address = rest[start..end].trim_end_matches([')', ']', ',', '.', ':', ';']);
        out.push_str(&rest[..start]);
        out.push_str(&redact_url_for_log(address));
        rest = &rest[start + address.len().max(separator + 3 - start)..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_url_for_log_removes_userinfo_query_and_fragment() {
        assert_eq!(
            redact_url_for_log("https://user:secret@example.com:8443/doc/signed?sig=abc123&exp=99#frag"),
            "https://example.com:8443/doc/signed"
        );
        assert_eq!(
            redact_url_for_log("https://token@example.com/path?bare_secret"),
            "https://example.com/path"
        );
        assert_eq!(
            redact_url_for_log("https://:pass@example.com/path#hash"),
            "https://example.com/path"
        );
        assert_eq!(
            redact_url_for_log("http://127.0.0.1:8080/page?sig=secret"),
            "http://127.0.0.1:8080/page"
        );
        assert_eq!(
            redact_url_for_log("http://[::1]:8080/page?sig=secret#sec"),
            "http://[::1]:8080/page"
        );
        assert_eq!(
            redact_url_for_log("https://example.com/clean/path"),
            "https://example.com/clean/path"
        );
    }

    #[test]
    fn redact_url_for_log_fails_closed_for_non_urls_or_hostless_urls() {
        for input in [
            "not a url?sig=secret",
            "https://ex ample.com/path?sig=secret",
            "file:///etc/passwd",
            "data:text/html,secret",
            "javascript:alert('secret')",
            "user:secret@example.com/path?sig=1",
            "",
        ] {
            assert_eq!(redact_url_for_log(input), REDACTED, "input '{input}'");
        }
    }

    #[test]
    fn redact_urls_in_text_redacts_each_address_and_keeps_the_rest() {
        assert_eq!(
            redact_urls_in_text("error sending request for url (https://h.test/x?sig=abc): timed out"),
            "error sending request for url (https://h.test/x): timed out"
        );
        assert_eq!(redact_urls_in_text("<inline>"), "<inline>");
    }

    #[test]
    fn redacted_headers_hide_only_sensitive_values_in_any_case() {
        let map = HashMap::from([
            ("Cookie".to_owned(), "sid=s3cr3t".to_owned()),
            ("PROXY-AUTHORIZATION".to_owned(), "Basic dXNlcjpwdw==".to_owned()),
            ("accept".to_owned(), "text/html".to_owned()),
        ]);
        let debug = format!("{:?}", RedactedHeaders(&map));
        assert!(
            !debug.contains("s3cr3t") && !debug.contains("dXNlcjpwdw"),
            "got {debug}"
        );
        assert!(debug.contains(r#""Cookie": "***""#), "got {debug}");
        assert!(debug.contains(r#""PROXY-AUTHORIZATION": "***""#), "got {debug}");
        assert!(debug.contains(r#""accept": "text/html""#), "got {debug}");
    }
}
