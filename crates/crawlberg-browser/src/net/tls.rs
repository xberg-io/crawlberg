//! Which certificate authorities a TLS client trusts.
//!
//! The same choice as `crawlberg::net::tls`, which this crate cannot reach: crawlberg depends on it.

/// The start of every HTTP client. On Android it trusts the bundled Mozilla roots, because the platform
/// certificate verifier panics there unless the application initialised it through the JVM.
pub(crate) fn client_builder() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    #[cfg(target_os = "android")]
    let builder = builder.tls_certs_only(
        webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .filter_map(|root| reqwest::Certificate::from_der(root).ok()),
    );
    builder
}
