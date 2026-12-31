//! Which certificate authorities a TLS client trusts.
//!
//! The platform's certificate verifier panics on Android unless the application initialised it through the JVM
//! with a Kotlin class on its class path, which no crawlberg binding does. Every client there trusts the bundled
//! Mozilla roots instead (ADR 0010). Elsewhere the platform verifier stays.

/// The start of every HTTP client.
///
/// wasm32 does not use this: the host's `fetch` does TLS there.
#[cfg(not(target_os = "android"))]
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
}

/// The start of every HTTP client.
#[cfg(target_os = "android")]
pub fn client_builder() -> reqwest::ClientBuilder {
    trusting_only(reqwest::Client::builder(), webpki_root_certs::TLS_SERVER_ROOT_CERTS)
}

/// `builder` trusting the authorities in `roots` and no other, without the platform verifier.
#[cfg(any(target_os = "android", test))]
fn trusting_only<R: AsRef<[u8]>>(builder: reqwest::ClientBuilder, roots: &[R]) -> reqwest::ClientBuilder {
    // ~keep A root that does not parse is left out, which trusts less, never more.
    builder.tls_certs_only(
        roots
            .iter()
            .filter_map(|root| reqwest::Certificate::from_der(root.as_ref()).ok()),
    )
}

#[cfg(feature = "browser-chromiumoxide")]
use tokio_rustls::rustls::{ClientConfig, ConfigBuilder, WantsVerifier, client::WantsClientCert};

/// The certificate check of a connection that does not go through reqwest.
#[cfg(all(feature = "browser-chromiumoxide", not(target_os = "android")))]
pub(crate) fn with_certificate_check(
    builder: ConfigBuilder<ClientConfig, WantsVerifier>,
) -> Result<ConfigBuilder<ClientConfig, WantsClientCert>, tokio_rustls::rustls::Error> {
    use rustls_platform_verifier::BuilderVerifierExt as _;
    builder.with_platform_verifier()
}

/// The certificate check of a connection that does not go through reqwest.
#[cfg(all(feature = "browser-chromiumoxide", target_os = "android"))]
pub(crate) fn with_certificate_check(
    builder: ConfigBuilder<ClientConfig, WantsVerifier>,
) -> Result<ConfigBuilder<ClientConfig, WantsClientCert>, tokio_rustls::rustls::Error> {
    Ok(with_roots(builder, webpki_root_certs::TLS_SERVER_ROOT_CERTS))
}

#[cfg(all(feature = "browser-chromiumoxide", any(target_os = "android", test)))]
fn with_roots(
    builder: ConfigBuilder<ClientConfig, WantsVerifier>,
    roots: &[tokio_rustls::rustls::pki_types::CertificateDer<'static>],
) -> ConfigBuilder<ClientConfig, WantsClientCert> {
    let mut store = tokio_rustls::rustls::RootCertStore::empty();
    store.add_parsable_certificates(roots.iter().cloned());
    builder.with_root_certificates(store)
}

#[cfg(test)]
#[path = "tls_tests.rs"]
mod tests;
