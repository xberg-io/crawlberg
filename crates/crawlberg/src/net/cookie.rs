//! `Set-Cookie` `Domain=` attribute validation.
//!
//! Enforces the [RFC 6265 §5.3](https://datatracker.ietf.org/doc/html/rfc6265#section-5.3)
//! domain-match rule (a response may only set a cookie scoped to its own host or a
//! parent of it) plus the public-suffix rule of step 5, so a response cannot plant a
//! cookie shared by every unrelated site under a public suffix (a hosting suffix such as
//! `onrender.com` or `github.io`, a country suffix such as `co.il`, or a bare TLD). The
//! suffixes come from the Mozilla Public Suffix List that the [`psl`] crate compiles in.
//!
//! [`PolicyCookieStore`] applies these checks to the cookie parser behind reqwest before
//! storing a cookie, so `http::build_client` can hand it to
//! `ClientBuilder::cookie_provider` in place of the unvalidated `cookie_store(true)`.

#[cfg(any(feature = "browser-chromiumoxide", feature = "browser-native"))]
use std::collections::{HashMap, HashSet};
use std::sync::{PoisonError, RwLock};

use reqwest::cookie::CookieStore;
#[cfg(test)]
use reqwest::cookie::Jar;
use reqwest::header::HeaderValue;

/// Error rejecting a cookie's `Domain` attribute.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CookieDomainError {
    /// The `Domain` attribute is neither the response host nor a parent of it. Accepting
    /// it would let any origin set a cookie scoped to an unrelated host.
    #[error("cookie domain '{domain}' does not domain-match response host '{host}'")]
    NotDomainMatch {
        /// The response host that sent the `Set-Cookie` header.
        host: String,
        /// The offending `Domain` attribute value.
        domain: String,
    },
    /// The `Domain` attribute, though it domain-matches, names a public suffix. Accepting
    /// it would create a cookie shared by every unrelated site under that suffix.
    #[error("cookie domain '{0}' is a public suffix")]
    PublicSuffix(String),
}

/// RFC 6265 §5.1.3 domain-match: `domain` and `host` are identical, or `host` is a
/// subdomain of `domain` (with a `.` boundary, not merely a matching substring). Both
/// arguments are compared case-insensitively; `domain` is used without a leading dot.
fn is_domain_match(host: &str, domain: &str) -> bool {
    host.eq_ignore_ascii_case(domain) || {
        let domain_lower = domain.to_ascii_lowercase();
        host.to_ascii_lowercase().ends_with(&format!(".{domain_lower}"))
    }
}

/// Whether `domain` (lower-case, no leading dot) is a public suffix of the Mozilla Public
/// Suffix List, including an unlisted top-level label, which the list's implicit `*` rule
/// treats as a suffix.
fn is_public_suffix(domain: &str) -> bool {
    psl::suffix(domain.as_bytes()).is_some_and(|suffix| suffix.as_bytes() == domain.as_bytes())
}

/// Validate a cookie's `Domain` attribute against the host that sent it and give the scope
/// the cookie gets: `Ok(None)` for a host-only cookie, `Ok(Some(domain))` for a domain
/// cookie, with `domain` in lower case and without its leading dot.
///
/// `domain_attr` is the raw `Domain=` value from a `Set-Cookie` header (a leading dot,
/// if present, is stripped per RFC 6265 §5.2.3 before comparison). An empty attribute —
/// including one that was only a leading dot — is treated as absent (a host-only cookie)
/// and always passes: there is nothing to validate. A `Domain` that is a public suffix and
/// is `host` itself gives a host-only cookie as well (RFC 6265 §5.3 step 5), so `onrender.com`
/// keeps a cookie it sets with `Domain=onrender.com` and no other site under the suffix
/// receives it.
///
/// # Errors
///
/// Returns [`CookieDomainError::NotDomainMatch`] if `host` is not `domain_attr` and not a
/// subdomain of it, or [`CookieDomainError::PublicSuffix`] if `domain_attr` names a public
/// suffix of the Public Suffix List that is not `host` itself.
pub fn validate_cookie_domain(host: &str, domain_attr: &str) -> Result<Option<String>, CookieDomainError> {
    let domain = domain_attr.trim().trim_start_matches('.');
    if domain.is_empty() {
        return Ok(None);
    }

    if !is_domain_match(host, domain) {
        return Err(CookieDomainError::NotDomainMatch {
            host: host.to_owned(),
            domain: domain.to_owned(),
        });
    }

    let domain = domain.to_ascii_lowercase();
    if is_public_suffix(&domain) {
        if host.eq_ignore_ascii_case(&domain) {
            return Ok(None);
        }
        return Err(CookieDomainError::PublicSuffix(domain));
    }

    Ok(Some(domain))
}

/// The value of an attribute that the cookie parser of reqwest's jar reads as `Domain`: the
/// key before the first `=` matches case-insensitively once trimmed, and the value, trimmed,
/// must be non-empty. ~keep The same reading as `cookie` 0.18's `parse_inner`, so admission
/// sees the attribute the jar stores.
fn domain_attribute_value(attr: &str) -> Option<&str> {
    let (key, value) = attr.split_once('=')?;
    let value = value.trim();
    (key.trim().eq_ignore_ascii_case("domain") && !value.is_empty()).then_some(value)
}

/// The `Domain` the jar takes from a raw `Set-Cookie` header: the last non-empty one, since
/// each later attribute replaces the earlier (RFC 6265 section 5.2.3 and the `cookie` crate).
fn domain_attribute(raw_set_cookie: &str) -> Option<String> {
    raw_set_cookie
        .split(';')
        .skip(1)
        .filter_map(domain_attribute_value)
        .last()
        .map(str::to_owned)
}

/// The raw `Set-Cookie` header without its `Domain=` attributes: the header of the host-only
/// cookie that RFC 6265 §5.3 step 5 stores when `Domain` is the host's own public suffix.
fn without_domain_attribute(raw_set_cookie: &str) -> String {
    let mut parts = raw_set_cookie.split(';');
    let mut header = parts.next().unwrap_or_default().to_owned();
    for attr in parts.filter(|attr| domain_attribute_value(attr).is_none()) {
        header.push(';');
        header.push_str(attr);
    }
    header
}

/// Snapshot of an unexpired cookie held by [`PolicyCookieStore`], preserving its RFC 6265 scope
/// so browser renderers can seed their cookie jars without widening or dropping attributes.
#[cfg(any(test, feature = "browser-chromiumoxide", feature = "browser-native"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredCookie {
    pub(crate) name: String,
    pub(crate) value: String,
    pub(crate) domain: String,
    pub(crate) path: String,
    pub(crate) secure: bool,
    pub(crate) http_only: bool,
    pub(crate) host_only: bool,
    pub(crate) same_site: Option<String>,
    pub(crate) expires_unix_secs: Option<i64>,
}

#[cfg(any(feature = "browser-chromiumoxide", feature = "browser-native"))]
/// The place a cookie takes in [`PolicyCookieStore`], which keys a host-only and a domain cookie
/// by the same domain string.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct StoreSlot {
    domain: String,
    path: String,
    name: String,
}

#[cfg(any(feature = "browser-chromiumoxide", feature = "browser-native"))]
impl StoreSlot {
    pub(crate) fn new(domain: &str, path: &str, name: &str) -> Self {
        Self {
            domain: domain.trim_start_matches('.').to_ascii_lowercase(),
            path: path.to_owned(),
            name: name.to_owned(),
        }
    }
}

/// One write of a browser's cookie change into [`PolicyCookieStore`].
#[cfg(any(feature = "browser-chromiumoxide", feature = "browser-native"))]
pub(crate) struct CookieWrite {
    pub(crate) slot: StoreSlot,
    /// The origin the write is admitted as.
    pub(crate) url: url::Url,
    pub(crate) header: HeaderValue,
    /// The values the slot may hold for the write to apply, `None` in the list standing for no
    /// cookie. Without a list the write applies whatever the slot holds.
    pub(crate) expected: Option<Vec<Option<String>>>,
}

/// The writes that merge one render's cookie changes back into the store: every deletion first,
/// then every upsert.
#[cfg(any(feature = "browser-chromiumoxide", feature = "browser-native"))]
pub(crate) struct CookieMerge<'a, C> {
    pub(crate) deletions: Vec<&'a C>,
    /// Each new or changed cookie.
    pub(crate) upserts: Vec<&'a C>,
}

/// Plan the merge of a render whose jar was seeded with `seed` from `store`, held `before` when
/// the page started to load, and holds `after`. `identity` is what makes two cookies one cookie
/// in the renderer's jar: its store slot and whatever else tells it apart there.
///
/// ~keep A cookie held before the render but not seeded belongs to the owner of an external
/// ~keep browser: it is neither copied nor deleted. A seeded cookie the page still holds is not
/// ~keep overwritten by an unseeded cookie that shares its slot. What the store holds by the time
/// ~keep of the write is checked by [`PolicyCookieStore::write_cookies`].
#[cfg(any(feature = "browser-chromiumoxide", feature = "browser-native"))]
pub(crate) fn plan_cookie_merge<'a, C, K: std::hash::Hash + Eq>(
    seed: &[C],
    before: &'a [C],
    after: &'a [C],
    identity: impl Fn(&C) -> (StoreSlot, K),
    unchanged: impl Fn(&C, &C) -> bool,
) -> CookieMerge<'a, C> {
    let seeded: HashSet<(StoreSlot, K)> = seed.iter().map(&identity).collect();
    let kept: HashSet<StoreSlot> = after
        .iter()
        .map(&identity)
        .filter(|id| seeded.contains(id))
        .map(|(slot, _)| slot)
        .collect();
    let mut remaining: HashMap<(StoreSlot, K), &'a C> =
        before.iter().map(|cookie| (identity(cookie), cookie)).collect();

    let mut upserts = Vec::new();
    for cookie in after {
        let id = identity(cookie);
        let previous = remaining.remove(&id);
        if previous.is_some_and(|previous| unchanged(previous, cookie)) {
            continue;
        }
        if !seeded.contains(&id) && (previous.is_some() || kept.contains(&id.0)) {
            continue;
        }
        upserts.push(cookie);
    }
    let deletions = remaining
        .into_iter()
        .filter(|(id, _)| seeded.contains(id))
        .map(|(_, cookie)| cookie)
        .collect();
    CookieMerge { deletions, upserts }
}

/// [`reqwest::cookie::CookieStore`] that enforces [`validate_cookie_domain`] on every
/// `Set-Cookie` header before storing it with reqwest's underlying cookie parser.
/// Reads and admission share a lock so an insecure response cannot transiently replace a Secure cookie.
///
/// Wire in place of `ClientBuilder::cookie_store(true)`:
///
/// ```
/// use std::sync::Arc;
/// use crawlberg::net::cookie::PolicyCookieStore;
///
/// let builder = reqwest::Client::builder()
///     .cookie_provider(Arc::new(PolicyCookieStore::default()));
/// let _ = builder;
/// ```
#[derive(Debug, Default)]
pub struct PolicyCookieStore {
    inner: RwLock<cookie_store::CookieStore>,
    /// The cookies of the one crawl this store is for, which each response sent with the store
    /// reports to.
    #[cfg(feature = "browser-chromiumoxide")]
    crawl: Option<std::sync::Arc<crate::browser::CrawlCookies>>,
}

#[cfg(feature = "browser-chromiumoxide")]
impl PolicyCookieStore {
    /// An empty store for the one crawl that has `crawl_cookies`.
    pub(crate) fn for_crawl(crawl_cookies: std::sync::Arc<crate::browser::CrawlCookies>) -> Self {
        Self {
            crawl: Some(crawl_cookies),
            ..Self::default()
        }
    }

    /// Tell the crawl of this store what a response from `url` did to its cookies.
    pub(crate) fn report_response(&self, url: &url::Url, headers: &reqwest::header::HeaderMap) {
        if let Some(crawl_cookies) = &self.crawl {
            crawl_cookies.absorb_http_response(url.as_str(), &crate::http::build_headers_map(headers));
        }
    }
}

#[cfg(any(test, feature = "browser-chromiumoxide", feature = "browser-native"))]
impl PolicyCookieStore {
    /// Return every unexpired cookie currently in the store with its domain, path, and
    /// host-only scope intact.
    pub(crate) fn unexpired_cookies(&self) -> Vec<StoredCookie> {
        let store = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        store
            .iter_unexpired()
            .filter_map(|cookie| {
                let (domain, host_only) = match &cookie.domain {
                    cookie_store::CookieDomain::HostOnly(host) => (host.clone(), true),
                    cookie_store::CookieDomain::Suffix(suffix) => (suffix.clone(), false),
                    cookie_store::CookieDomain::NotPresent | cookie_store::CookieDomain::Empty => return None,
                };
                Some(StoredCookie {
                    name: cookie.name().to_owned(),
                    value: cookie.value().to_owned(),
                    domain,
                    path: String::from(&cookie.path),
                    secure: cookie.secure() == Some(true),
                    http_only: cookie.http_only() == Some(true),
                    host_only,
                    same_site: cookie.same_site().map(|site| site.to_string()),
                    expires_unix_secs: match &cookie.expires {
                        cookie_store::CookieExpiration::AtUtc(expiry) => Some(expiry.unix_timestamp()),
                        cookie_store::CookieExpiration::SessionEnd => None,
                    },
                })
            })
            .collect()
    }
}

#[cfg(any(feature = "browser-chromiumoxide", feature = "browser-native"))]
impl PolicyCookieStore {
    /// Apply `writes` in order, under one lock, and report which of them the store took.
    ///
    /// ~keep Every write is checked against what the store held before the first one: a render
    /// ~keep that moves a cookie between host-only and domain scope deletes and writes one slot.
    pub(crate) fn write_cookies(&self, writes: &[CookieWrite]) -> Vec<bool> {
        let admitted: Vec<Option<HeaderValue>> = writes
            .iter()
            .map(|write| admitted_header(write.url.host_str().unwrap_or_default(), &write.header))
            .collect();
        let mut store = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        let held: HashMap<StoreSlot, String> = store
            .iter_unexpired()
            .filter_map(|cookie| {
                let domain = cookie.domain.as_cow()?;
                let slot = StoreSlot::new(&domain, &cookie.path, cookie.name());
                Some((slot, cookie.value().to_owned()))
            })
            .collect();
        writes
            .iter()
            .zip(admitted)
            .map(|(write, header)| {
                let current = held.get(&write.slot).map(String::as_str);
                let unchanged = write
                    .expected
                    .as_ref()
                    .is_none_or(|expected| expected.iter().any(|value| value.as_deref() == current));
                unchanged && header.is_some_and(|header| insert_cookie(&mut store, &header, &write.url))
            })
            .collect()
    }
}

/// The header to store for a `Set-Cookie` header of `host`, or `None` when its `Domain` is refused.
fn admitted_header(host: &str, header: &HeaderValue) -> Option<HeaderValue> {
    let raw = header.to_str().ok()?;
    let Some(domain) = domain_attribute(raw) else {
        return Some(header.clone());
    };
    match validate_cookie_domain(host, &domain) {
        Ok(Some(_)) => Some(header.clone()),
        // ~keep The jar has no public suffix list: handed `Domain=onrender.com` from
        // onrender.com it would store a domain cookie and send it to every site
        // under the suffix. The host-only cookie of RFC 6265 §5.3 step 5 is the
        // header without the attribute.
        Ok(None) => HeaderValue::from_str(&without_domain_attribute(raw)).ok(),
        Err(e) => {
            // ~keep Dropping, not just logging: a public-suffix or spoofed
            // Domain must never reach the jar, or it would be replayed to
            // every host sharing that suffix.
            tracing::warn!(host = %host, error = %e, "dropping cookie with invalid domain");
            None
        }
    }
}

/// Put an admitted `header` from `url` into `store`, unless an insecure `url` may not write it.
fn insert_cookie(store: &mut cookie_store::CookieStore, header: &HeaderValue, url: &url::Url) -> bool {
    let Some(raw) = header.to_str().ok() else {
        return false;
    };
    let Ok(cookie) = cookie_store::Cookie::parse(raw, url) else {
        return false;
    };
    if !secure_cookie_source(url) && (cookie.secure() == Some(true) || shadows_secure_cookie(store, &cookie)) {
        return false;
    }
    match store.insert(cookie.into_owned(), url) {
        Ok(_) => true,
        Err(error) => {
            tracing::debug!(error = %error, "dropping a response cookie the jar would not store");
            false
        }
    }
}

impl CookieStore for PolicyCookieStore {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &url::Url) {
        let host = url.host_str().unwrap_or_default();
        let permitted: Vec<HeaderValue> = cookie_headers
            .filter_map(|header| admitted_header(host, header))
            .collect();
        let mut store = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        for header in permitted {
            insert_cookie(&mut store, &header, url);
        }
    }

    fn cookies(&self, url: &url::Url) -> Option<HeaderValue> {
        let store = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        let value = store
            .get_request_values(url)
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        (!value.is_empty())
            .then(|| HeaderValue::from_str(&value).ok())
            .flatten()
    }
}

fn secure_cookie_source(url: &url::Url) -> bool {
    url.scheme() == "https"
        || match url.host() {
            Some(url::Host::Domain(host)) => host == "localhost",
            Some(url::Host::Ipv4(address)) => address.is_loopback(),
            Some(url::Host::Ipv6(address)) => address.is_loopback(),
            None => false,
        }
}

fn shadows_secure_cookie(store: &cookie_store::CookieStore, incoming: &cookie_store::Cookie<'_>) -> bool {
    let Some(domain) = incoming.domain.as_cow() else {
        return false;
    };
    store.iter_unexpired().any(|existing| {
        if existing.secure() != Some(true) || existing.name() != incoming.name() {
            return false;
        }
        let Some(existing_domain) = existing.domain.as_cow() else {
            return false;
        };
        let path: &str = &incoming.path;
        let protected: &str = &existing.path;
        (is_domain_match(&domain, &existing_domain) || is_domain_match(&existing_domain, &domain))
            && (path == protected
                || (path.starts_with(protected)
                    && (protected.ends_with('/') || path.as_bytes().get(protected.len()) == Some(&b'/'))))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_domain_match_accepts_identical_host() {
        assert!(is_domain_match("example.com", "example.com"));
    }

    #[test]
    fn is_domain_match_accepts_parent_domain() {
        assert!(
            is_domain_match("api.example.com", "example.com"),
            "a subdomain's response may widen its cookie to the registrable parent"
        );
    }

    #[test]
    fn is_domain_match_rejects_unrelated_domain() {
        assert!(
            !is_domain_match("evil.example", "victim.example"),
            "an unrelated domain must not domain-match"
        );
    }

    #[test]
    fn is_domain_match_rejects_substring_that_is_not_a_label_boundary() {
        assert!(
            !is_domain_match("notexample.com", "example.com"),
            "'notexample.com' shares a suffix with 'example.com' but is not a subdomain of it"
        );
    }

    #[test]
    fn validate_cookie_domain_rejects_cross_origin_spoof() {
        // ~keep The literal attack: a response from evil.example claims Domain=victim.example.
        let err = validate_cookie_domain("evil.example", "victim.example")
            .expect_err("evil.example must not be able to scope a cookie to victim.example");
        assert_eq!(
            err,
            CookieDomainError::NotDomainMatch {
                host: "evil.example".to_owned(),
                domain: "victim.example".to_owned(),
            },
            "unexpected error variant: {err:?}"
        );
    }

    #[test]
    fn validate_cookie_domain_permits_legitimate_parent_widening() {
        validate_cookie_domain("api.example.com", "example.com")
            .expect("a subdomain must be able to widen a cookie to its own registrable parent");
    }

    #[test]
    fn validate_cookie_domain_permits_host_only_cookie() {
        validate_cookie_domain("example.com", "").expect("an absent/empty Domain is host-only and always valid");
    }

    #[test]
    fn validate_cookie_domain_strips_leading_dot() {
        validate_cookie_domain("api.example.com", ".example.com")
            .expect("a leading dot on the Domain attribute must not change the outcome");
    }

    #[test]
    fn validate_cookie_domain_rejects_known_public_suffix() {
        // ~keep A tenant of a shared hosting domain must not be able to plant a cookie for
        // every other tenant sharing that suffix.
        let err = validate_cookie_domain("evil-tenant.herokuapp.com", "herokuapp.com")
            .expect_err("herokuapp.com is a known public suffix and must be rejected");
        assert_eq!(
            err,
            CookieDomainError::PublicSuffix("herokuapp.com".to_owned()),
            "unexpected error variant: {err:?}"
        );
    }

    #[test]
    fn validate_cookie_domain_rejects_bare_tld() {
        let err =
            validate_cookie_domain("evil.com", "com").expect_err("a bare TLD must be rejected as a public suffix");
        assert_eq!(err, CookieDomainError::PublicSuffix("com".to_owned()));
    }

    #[test]
    fn validate_cookie_domain_rejects_a_suffix_of_the_public_suffix_list() {
        for (host, domain) in [("a.onrender.com", "onrender.com"), ("a.co.il", "co.il")] {
            assert_eq!(
                validate_cookie_domain(host, domain),
                Err(CookieDomainError::PublicSuffix(domain.to_owned())),
                "{domain} is a public suffix for {host}"
            );
        }
    }

    #[test]
    fn validate_cookie_domain_gives_the_suffix_host_itself_a_host_only_cookie() {
        assert_eq!(
            validate_cookie_domain("onrender.com", ".OnRender.com"),
            Ok(None),
            "RFC 6265 5.3 step 5: a Domain that is the host's own public suffix is host-only"
        );
        assert_eq!(
            validate_cookie_domain("api.example.com", ".Example.com"),
            Ok(Some("example.com".to_owned())),
            "a registrable domain gives a domain cookie in lower case without its dot"
        );
    }

    #[test]
    fn without_domain_attribute_keeps_every_other_attribute() {
        assert_eq!(
            without_domain_attribute("own=1; Path=/; DOMAIN=onrender.com; Secure; domain=.onrender.com"),
            "own=1; Path=/; Secure"
        );
        assert_eq!(without_domain_attribute("own=1"), "own=1");
    }

    #[test]
    fn domain_attribute_extracts_case_insensitively() {
        assert_eq!(
            domain_attribute("session=abc; Domain=victim.example; Path=/"),
            Some("victim.example".to_owned())
        );
        assert_eq!(
            domain_attribute("session=abc; DOMAIN=victim.example"),
            Some("victim.example".to_owned())
        );
    }

    #[test]
    fn domain_attribute_returns_none_when_absent() {
        assert_eq!(domain_attribute("session=abc; Path=/; HttpOnly"), None);
    }

    #[test]
    fn bare_reqwest_jar_already_rejects_the_literal_cross_domain_spoof() {
        // ~keep Documents that reqwest's own cookie_store crate already enforces
        // domain-match at insertion (Error::DomainMismatch), independent of this module.
        // The PolicyCookieStore tests below exercise the gap that remains: no
        // public-suffix check, which the literal single-domain attack does not cover.
        let jar = Jar::default();
        let evil_url = "http://evil.example/".parse::<url::Url>().unwrap();
        jar.add_cookie_str("session=stolen; Domain=victim.example", &evil_url);

        let victim_url = "http://victim.example/".parse::<url::Url>().unwrap();
        assert_eq!(
            jar.cookies(&victim_url),
            None,
            "reqwest's bare Jar must not replay a cross-origin Domain-spoofed cookie"
        );
    }

    #[test]
    fn bare_reqwest_jar_leaks_a_public_suffix_cookie_across_tenants() {
        // ~keep Proves the live gap PolicyCookieStore closes: reqwest's Jar performs no
        // public-suffix check, so a cookie scoped to a shared hosting suffix set by one
        // tenant IS replayed to a different, unrelated tenant of that same suffix.
        let jar = Jar::default();
        let evil_tenant = "http://evil-tenant.herokuapp.com/".parse::<url::Url>().unwrap();
        jar.add_cookie_str("session=stolen; Domain=herokuapp.com", &evil_tenant);

        let victim_tenant = "http://victim-tenant.herokuapp.com/".parse::<url::Url>().unwrap();
        assert!(
            jar.cookies(&victim_tenant).is_some(),
            "expected the unguarded reqwest Jar to leak the public-suffix cookie across tenants"
        );
    }

    #[test]
    fn policy_cookie_store_rejects_public_suffix_cookie_across_tenants() {
        let store = PolicyCookieStore::default();
        let evil_tenant = "http://evil-tenant.herokuapp.com/".parse::<url::Url>().unwrap();
        let header = HeaderValue::from_static("session=stolen; Domain=herokuapp.com");
        store.set_cookies(&mut std::iter::once(&header), &evil_tenant);

        let victim_tenant = "http://victim-tenant.herokuapp.com/".parse::<url::Url>().unwrap();
        assert_eq!(
            store.cookies(&victim_tenant),
            None,
            "PolicyCookieStore must not replay a public-suffix cookie to an unrelated tenant"
        );
    }

    #[test]
    fn policy_cookie_store_rejects_cross_origin_domain_spoof() {
        let store = PolicyCookieStore::default();
        let evil_url = "http://evil.example/".parse::<url::Url>().unwrap();
        let header = HeaderValue::from_static("session=stolen; Domain=victim.example");
        store.set_cookies(&mut std::iter::once(&header), &evil_url);

        let victim_url = "http://victim.example/".parse::<url::Url>().unwrap();
        assert_eq!(
            store.cookies(&victim_url),
            None,
            "PolicyCookieStore must not replay a Domain-spoofed cookie to the claimed host"
        );
    }

    #[test]
    fn policy_cookie_store_still_stores_legitimate_cookies() {
        let store = PolicyCookieStore::default();
        let url = "http://example.com/".parse::<url::Url>().unwrap();
        let header = HeaderValue::from_static("session=abc123; Path=/");
        store.set_cookies(&mut std::iter::once(&header), &url);

        let cookies = store
            .cookies(&url)
            .expect("a valid host-only cookie must be stored and returned");
        assert!(
            cookies.to_str().unwrap().contains("session=abc123"),
            "expected session=abc123 in {cookies:?}"
        );
    }

    #[test]
    fn policy_cookie_store_permits_legitimate_parent_widening() {
        let store = PolicyCookieStore::default();
        let sub_url = "http://api.example.com/".parse::<url::Url>().unwrap();
        let header = HeaderValue::from_static("session=abc123; Domain=example.com");
        store.set_cookies(&mut std::iter::once(&header), &sub_url);

        let parent_url = "http://example.com/".parse::<url::Url>().unwrap();
        let cookies = store
            .cookies(&parent_url)
            .expect("a cookie legitimately widened to its own registrable parent must be sent there");
        assert!(cookies.to_str().unwrap().contains("session=abc123"));
    }

    #[test]
    fn policy_cookie_store_never_sends_a_public_suffix_cookie_to_another_site() {
        // ~keep The rows of #762: a suffix the public suffix list knows never crosses sites,
        // ~keep whatever any fixed list says; a registrable domain under a suffix still does.
        for (setter, raw, other, sent) in [
            (
                "http://a.onrender.com/",
                "psl=1; Domain=onrender.com",
                "http://b.onrender.com/",
                false,
            ),
            ("http://a.co.il/", "psl=2; Domain=co.il", "http://b.co.il/", false),
            (
                "http://a.github.io/",
                "listed=3; Domain=github.io",
                "http://b.github.io/",
                false,
            ),
            (
                "http://a.example.org/",
                "control=4; Domain=example.org",
                "http://b.example.org/",
                true,
            ),
        ] {
            let store = PolicyCookieStore::default();
            let header = HeaderValue::from_str(raw).unwrap();
            store.set_cookies(&mut std::iter::once(&header), &setter.parse::<url::Url>().unwrap());
            let cookies = store.cookies(&other.parse::<url::Url>().unwrap());
            assert_eq!(
                cookies.is_some(),
                sent,
                "{raw} set from {setter}, then a request to {other} carries {cookies:?}"
            );
        }
    }

    #[test]
    fn policy_cookie_store_admits_the_domain_the_jar_would_use() {
        // ~keep reqwest 0.13.5 / cookie 0.18.2 take the last non-empty Domain and trim the
        // ~keep attribute key; admission must validate that one, not the first or an unspaced match.
        for (setter, raw, other) in [
            (
                "http://a.onrender.com/",
                "s=1; Domain=a.onrender.com; Domain=onrender.com",
                "http://b.onrender.com/",
            ),
            (
                "http://a.onrender.com/",
                "s=2; Domain = onrender.com",
                "http://b.onrender.com/",
            ),
            (
                "http://a.onrender.com/",
                "s=3; Domain=onrender.com; Domain=a.onrender.com; Domain=onrender.com",
                "http://b.onrender.com/",
            ),
            (
                "http://a.onrender.com/",
                "s=4; Domain=evil.test; Domain=onrender.com",
                "http://b.onrender.com/",
            ),
        ] {
            let store = PolicyCookieStore::default();
            let header = HeaderValue::from_str(raw).unwrap();
            store.set_cookies(&mut std::iter::once(&header), &setter.parse::<url::Url>().unwrap());
            assert_eq!(
                store.cookies(&other.parse::<url::Url>().unwrap()),
                None,
                "{raw} set from {setter} reached {other}"
            );
        }
    }

    #[test]
    fn policy_cookie_store_stores_the_last_domain_in_either_order() {
        let store = PolicyCookieStore::default();
        let setter = "http://a.example.org/".parse::<url::Url>().unwrap();
        let header = HeaderValue::from_static("s=1; Domain=evil.test; Domain=example.org");
        store.set_cookies(&mut std::iter::once(&header), &setter);
        let sent = store.cookies(&"http://b.example.org/".parse::<url::Url>().unwrap());
        assert!(
            sent.is_some_and(|value| value.to_str().is_ok_and(|v| v.contains("s=1"))),
            "the last Domain, example.org, is the one the jar stores and sends"
        );
        let store = PolicyCookieStore::default();
        let header = HeaderValue::from_static("s=2; Domain=example.org; Domain=evil.test");
        store.set_cookies(&mut std::iter::once(&header), &setter);
        assert_eq!(
            store.cookies(&setter),
            None,
            "the last Domain, evil.test, does not match and the cookie is dropped"
        );
    }

    #[test]
    fn policy_cookie_store_agrees_with_the_result_metadata_on_a_repeated_domain() {
        let host = "http://127.0.0.1/".parse::<url::Url>().unwrap();
        let raw = "lastwins=16; Domain=other.test; Domain=127.0.0.1";
        let store = PolicyCookieStore::default();
        let header = HeaderValue::from_static(raw);
        store.set_cookies(&mut std::iter::once(&header), &host);
        let sent = store
            .cookies(&host)
            .expect("the jar stores the last Domain, the host itself");
        assert!(sent.to_str().unwrap().contains("lastwins=16"), "sent {sent:?}");
        let headers = std::collections::HashMap::from([("set-cookie".to_owned(), vec![raw.to_owned()])]);
        let listed = crate::http::result_cookies_from_hashmap(host.as_str(), &headers);
        assert_eq!(listed.len(), 1, "result metadata lists what the jar stored");
    }

    #[test]
    fn policy_cookie_store_keeps_the_suffix_hosts_own_cookie_host_only() {
        // ~keep RFC 6265 5.3 step 5: a Domain that is the request host's own public suffix
        // ~keep gives a host-only cookie: sent back to the host, never to another site under it.
        let store = PolicyCookieStore::default();
        let host = "http://onrender.com/".parse::<url::Url>().unwrap();
        let header = HeaderValue::from_static("own=1; Domain=onrender.com");
        store.set_cookies(&mut std::iter::once(&header), &host);

        let sent = store.cookies(&host).expect("the suffix host keeps its own cookie");
        assert!(sent.to_str().unwrap().contains("own=1"), "expected own=1 in {sent:?}");
        let other = "http://b.onrender.com/".parse::<url::Url>().unwrap();
        assert_eq!(
            store.cookies(&other),
            None,
            "a host-only cookie of the suffix host must not reach another site under it"
        );
    }

    fn store_cookie(store: &PolicyCookieStore, source: &str, raw: &str) {
        let header = HeaderValue::from_str(raw).expect("test cookie");
        let source = url::Url::parse(source).expect("source URL");
        store.set_cookies(&mut std::iter::once(&header), &source);
    }

    fn sent_cookies(store: &PolicyCookieStore, target: &str) -> Vec<String> {
        let target = url::Url::parse(target).expect("target URL");
        let mut cookies = store
            .cookies(&target)
            .map(|header| {
                header
                    .to_str()
                    .expect("cookie header")
                    .split("; ")
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        cookies.sort_unstable();
        cookies
    }

    #[test]
    fn should_reject_insecure_shadowing_at_the_same_or_a_child_cookie_path() {
        let store = PolicyCookieStore::default();
        store_cookie(
            &store,
            "https://a.example.org/private",
            "session=protected; Secure; Domain=example.org; Path=/private",
        );
        for raw in [
            "session=attack; Domain=example.org; Path=/private/child",
            "session=attack; Domain=example.org; Path=/private",
            "session=; Domain=example.org; Path=/private; Max-Age=0",
        ] {
            store_cookie(&store, "http://a.example.org/private/child", raw);
            assert_eq!(
                sent_cookies(&store, "https://a.example.org/private/child"),
                ["session=protected"],
                "{raw}"
            );
            assert_eq!(
                sent_cookies(&store, "http://a.example.org/private/child"),
                Vec::<String>::new(),
                "{raw}"
            );
        }
    }

    #[test]
    fn should_allow_insecure_cookies_with_unrelated_paths_domains_or_names() {
        for (source, raw, target, expected) in [
            (
                "http://a.example.org/public",
                "session=allowed; Path=/public",
                "https://a.example.org/public",
                vec!["session=allowed"],
            ),
            (
                "http://a.example.org/private-other",
                "session=allowed; Path=/private-other",
                "https://a.example.org/private-other",
                vec!["session=allowed"],
            ),
            (
                "http://other.org/private",
                "session=allowed; Path=/private",
                "https://other.org/private",
                vec!["session=allowed"],
            ),
            (
                "http://a.example.org/private",
                "other=allowed; Path=/private",
                "https://a.example.org/private",
                vec!["other=allowed", "session=protected"],
            ),
        ] {
            let store = PolicyCookieStore::default();
            store_cookie(
                &store,
                "https://a.example.org/private",
                "session=protected; Secure; Domain=example.org; Path=/private",
            );
            store_cookie(&store, source, raw);
            assert_eq!(sent_cookies(&store, target), expected, "{raw} from {source}");
            let protected = sent_cookies(&store, "https://a.example.org/private");
            assert_eq!(
                protected
                    .iter()
                    .filter(|cookie| cookie.starts_with("session="))
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                ["session=protected"]
            );
        }
    }

    #[test]
    fn should_allow_secure_origins_to_replace_and_delete_protected_cookies() {
        let store = PolicyCookieStore::default();
        let source = "https://example.org/private";
        store_cookie(&store, source, "session=protected; Secure; Path=/private");
        store_cookie(&store, source, "session=replaced; Secure; Path=/private");
        assert_eq!(sent_cookies(&store, source), ["session=replaced"]);
        store_cookie(&store, source, "session=; Path=/private; Max-Age=0");
        assert_eq!(sent_cookies(&store, source), Vec::<String>::new());
    }

    #[test]
    fn should_accept_localhost_and_loopback_as_secure_cookie_sources() {
        for source in ["http://localhost/", "http://127.0.0.1/", "http://[::1]/"] {
            let store = PolicyCookieStore::default();
            store_cookie(&store, source, "session=first; Secure; Path=/");
            assert_eq!(sent_cookies(&store, source), ["session=first"], "{source}");
            store_cookie(&store, source, "session=second; Secure; Path=/");
            assert_eq!(sent_cookies(&store, source), ["session=second"], "{source}");
        }
    }

    #[test]
    fn should_reject_secure_cookies_from_plain_http_localhost_subdomains() {
        let store = PolicyCookieStore::default();
        let source = "http://a.localhost/";
        store_cookie(&store, source, "secure=rejected; Secure; Path=/");
        store_cookie(&store, source, "ordinary=allowed; Path=/");
        assert_eq!(sent_cookies(&store, source), ["ordinary=allowed"]);
        assert_eq!(sent_cookies(&store, "https://a.localhost/"), ["ordinary=allowed"]);
    }

    #[test]
    fn unexpired_cookies_preserves_scope_and_skips_expired() {
        let store = PolicyCookieStore::default();
        store_cookie(
            &store,
            "https://sub.example.org/app/login",
            "host=1; Path=/app; Secure; HttpOnly; SameSite=Strict",
        );
        store_cookie(
            &store,
            "https://sub.example.org/app/login",
            "wide=2; Domain=example.org; Path=/; Max-Age=3600",
        );
        store_cookie(&store, "https://sub.example.org/app/login", "gone=3; Path=/; Max-Age=0");

        let mut cookies = store.unexpired_cookies();
        cookies.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(cookies.len(), 2);

        let host = &cookies[0];
        assert_eq!(host.name, "host");
        assert_eq!(host.value, "1");
        assert_eq!(host.domain, "sub.example.org");
        assert_eq!(host.path, "/app");
        assert!(host.secure);
        assert!(host.http_only);
        assert!(host.host_only);
        assert_eq!(host.same_site.as_deref(), Some("Strict"));
        assert_eq!(host.expires_unix_secs, None);

        let wide = &cookies[1];
        assert_eq!(wide.name, "wide");
        assert_eq!(wide.value, "2");
        assert_eq!(wide.domain, "example.org");
        assert_eq!(wide.path, "/");
        assert!(!wide.secure);
        assert!(!wide.http_only);
        assert!(!wide.host_only);
        assert!(wide.expires_unix_secs.is_some());
    }
}
