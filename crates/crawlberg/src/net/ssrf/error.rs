//! The error type returned by SSRF validation.

/// SSRF validation error.
#[derive(Debug, thiserror::Error)]
#[cfg_attr(alef, alef(exception_base = "CrawlError"))]
#[non_exhaustive]
pub enum SsrfError {
    /// URL denied by SSRF policy: private IP, metadata IP, etc.
    #[error("denied by SSRF policy: {reason}")]
    DeniedByPolicy {
        /// Stable category of the denial: `"loopback"`, `"private_network"`,
        /// `"link_local"`, `"unique_local"`, `"multicast"`, `"unspecified"`, or
        /// `"configured_network"`.
        reason: &'static str,
    },

    /// Host not on allowlist when an allowlist is configured.
    #[error("host not on allowlist")]
    NotOnAllowlist,

    /// SSRF policy entry is not a parseable CIDR block.
    #[error("invalid CIDR in SSRF policy: {0}")]
    InvalidCidr(String),

    /// DNS resolution failed for hostname.
    #[error("dns resolution failed: {0}")]
    DnsResolutionFailed(String),

    /// Invalid URL format.
    #[error("invalid URL: {0}")]
    InvalidUrl(String),

    /// URL scheme not in allowlist (e.g., `ftp://` when only `http`/`https` allowed).
    #[error("disallowed scheme: {0}")]
    DisallowedScheme(String),

    /// Too many HTTP redirects encountered during validation.
    #[error("too many redirects")]
    // ~keep Stable ABI code 101 distinguishes this error from CrawlError's same-named variant; never renumber.
    #[cfg_attr(alef, alef(error_code = 101))]
    TooManyRedirects,
}
