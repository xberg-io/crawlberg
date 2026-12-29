use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use chromiumoxide::cdp::browser_protocol::network::{Cookie, CookieParam, CookieSourceScheme, TimeSinceEpoch};
use chromiumoxide::cdp::browser_protocol::storage::{
    GetCookiesParams as StorageGetCookiesParams, SetCookiesParams as StorageSetCookiesParams,
};

use crate::error::CrawlError;
use crate::net::cookie::{CookieWrite, StoreSlot, plan_cookie_merge};
use crate::ssrf_intercept::Watch;
use crate::types::BrowserCookie;

/// The cookies the Chrome pages of one crawl have in common.
///
/// ~keep Each page has a browser context of its own, which the SSRF check needs: the context is
/// ~keep what ties a popup to its page's policy, and its disposal is what ends the page's pending
/// ~keep requests (xberg-io/crawlberg#506). So the pages cannot share Chrome's store. Each page
/// ~keep starts with a copy of these cookies in its own store, and what it changed is recorded
/// ~keep here when it ends. Chrome receives the full cookie attributes; HTTP requests use a
/// ~keep validated store for the same crawl. Partitioned cookies stay browser-only.
#[derive(Default)]
pub(crate) struct CrawlCookies {
    held: Mutex<Held>,
}

/// ~keep Prints no cookie: the values are credentials.
impl std::fmt::Debug for CrawlCookies {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CrawlCookies").finish_non_exhaustive()
    }
}

/// The cookies of a crawl, each with its place in the order Chrome made them.
///
/// ~keep Chrome sends the cookies of one path length oldest first, and a script reads them in
/// ~keep that order. A page's store makes the cookies it is given in the order of the list, so
/// ~keep the list keeps the order of the crawl's pages' stores.
#[derive(Default)]
struct Held {
    cookies: HashMap<Slot, (u64, BrowserCookie)>,
    made: u64,
    invalidated: HashMap<Slot, BrowserCookie>,
    /// The changes the HTTP store does not have yet.
    unsynced: HashMap<Slot, Pending>,
    /// What this crawl last wrote into each slot of the HTTP store, `None` for a deletion: by a
    /// copy of its cookies, or by a response of its own HTTP requests.
    written: HashMap<StoreSlot, Option<String>>,
}

/// A change of one cookie that is to be copied into the HTTP store.
struct Pending {
    cookie: BrowserCookie,
    deleted: bool,
    /// The value the page that made the change was given in the store slot. `None` for a change
    /// from a response the store has not seen, which is written without a check.
    given: Option<Option<String>>,
    /// Whether a page made the latest change.
    by_page: bool,
}

impl Held {
    /// Record `cookie` as a page left it. Chrome makes a cookie anew when its value changes,
    /// and keeps its age when only an attribute does.
    fn put(&mut self, slot: Slot, cookie: BrowserCookie) {
        let kept_age = self
            .cookies
            .get(&slot)
            .filter(|(_, held)| held.params.value == cookie.params.value)
            .map(|(age, _)| *age);
        let age = kept_age.unwrap_or_else(|| {
            self.made += 1;
            self.made
        });
        self.cookies.insert(slot, (age, cookie));
    }

    /// Note a change to copy into the HTTP store. A page's change on top of one not yet copied
    /// keeps the value the first page was given, which is what the store can still hold. A change
    /// on top of a response the store has not seen is written without a check, like the response.
    fn pend(&mut self, slot: Slot, cookie: BrowserCookie, deleted: bool, given: Option<Option<String>>) {
        let by_page = given.is_some();
        let given = match (self.unsynced.remove(&slot), given) {
            (Some(Pending { given: Some(first), .. }), Some(_)) => Some(first),
            (Some(Pending { given: None, .. }), Some(_)) => None,
            (_, given) => given,
        };
        self.unsynced.insert(
            slot,
            Pending {
                cookie,
                deleted,
                given,
                by_page,
            },
        );
    }
}

/// What makes two cookies one cookie in Chrome's store. A cookie for one host only has that
/// host as its `site`; a cookie with a `Domain` has the domain with its leading dot.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Slot {
    name: String,
    site: Option<String>,
    path: Option<String>,
    partition: Option<(String, bool)>,
}

impl Slot {
    fn of(cookie: &BrowserCookie) -> Self {
        let cookie = &cookie.params;
        let host = || {
            let url = url::Url::parse(cookie.url.as_deref()?).ok()?;
            url.host_str().map(str::to_owned)
        };
        Self {
            name: cookie.name.clone(),
            site: cookie.domain.clone().or_else(host),
            path: cookie.path.clone(),
            partition: cookie
                .partition_key
                .as_ref()
                .map(|key| (key.top_level_site.clone(), key.has_cross_site_ancestor)),
        }
    }

    /// The place the cookie takes in the HTTP store.
    fn store_slot(&self) -> StoreSlot {
        StoreSlot::new(
            self.site.as_deref().unwrap_or_default(),
            self.path.as_deref().unwrap_or("/"),
            &self.name,
        )
    }
}

impl CrawlCookies {
    /// The cookies a page that starts now is given.
    pub(crate) fn given(&self) -> Vec<BrowserCookie> {
        let held = self.lock();
        let mut cookies: Vec<(u64, BrowserCookie)> = held.cookies.values().cloned().collect();
        cookies.sort_unstable_by_key(|(age, _)| *age);
        let mut cookies: Vec<_> = cookies.into_iter().map(|(_, cookie)| cookie).collect();
        cookies.extend(held.invalidated.values().cloned());
        cookies
    }

    /// Record what a page did to the cookies it was `given`, from the cookies it `left`.
    ///
    /// ~keep Only the page's own changes are recorded. Pages of one crawl load at the same time,
    /// ~keep so a page ends with a copy that can be older than the crawl's: a cookie it left as
    /// ~keep it was given says nothing, and a cookie it no longer has is removed only while the
    /// ~keep crawl still holds the one the page was given.
    pub(crate) fn absorb(&self, given: &[BrowserCookie], left: &[BrowserCookie]) {
        let seeded: HashMap<StoreSlot, &str> = given
            .iter()
            .filter(|cookie| !is_invalidated(cookie) && cookie.params.partition_key.is_none())
            .map(|cookie| (Slot::of(cookie).store_slot(), cookie.params.value.as_str()))
            .collect();
        let seed = |slot: &Slot| seeded.get(&slot.store_slot()).map(|value| (*value).to_owned());
        let mut given: HashMap<Slot, &BrowserCookie> = given.iter().map(|cookie| (Slot::of(cookie), cookie)).collect();
        let mut held = self.lock();
        // ~keep `left` is in the order of the page's store: new cookies keep that order.
        for after in left {
            let slot = Slot::of(after);
            if given.remove(&slot).is_none_or(|before| before.params != after.params) {
                held.invalidated.remove(&slot);
                held.pend(slot.clone(), after.clone(), false, Some(seed(&slot)));
                held.put(slot, after.clone());
            }
        }
        for (slot, before) in given {
            if held
                .cookies
                .get(&slot)
                .is_some_and(|(_, held)| held.params == before.params)
            {
                held.cookies.remove(&slot);
                let seed = seed(&slot);
                held.pend(slot, before.clone(), true, Some(seed));
            }
        }
    }

    /// Copy the changes not yet copied, of pages and of bypass responses, to the crawl's HTTP jar.
    ///
    /// ~keep A page's change applies only while the jar holds what the page was given or what this
    /// ~keep crawl wrote there: anything else was written or deleted by another job since.
    pub(crate) fn sync_http_store(&self, store: &crate::net::cookie::PolicyCookieStore) {
        let mut held = self.lock();
        let mut pending: Vec<Pending> = held.unsynced.drain().map(|(_, pending)| pending).collect();
        // ~keep Deletions first: the store keys a host-only and a domain cookie alike.
        pending.sort_by_key(|pending| !pending.deleted);
        let mut writes = Vec::new();
        let mut values = Vec::new();
        for Pending {
            cookie,
            deleted,
            given,
            by_page,
        } in pending
        {
            let change = match (deleted, by_page) {
                (false, _) => Change::Set,
                (true, true) => Change::PageDeletion,
                (true, false) => Change::ResponseDeletion,
            };
            let Some(mut write) = browser_cookie_write(&cookie, change) else {
                continue;
            };
            write.expected = given.map(|given| {
                let mut expected = vec![given];
                expected.extend(held.written.get(&write.slot).cloned());
                expected
            });
            writes.push(write);
            values.push((!deleted).then_some(cookie.params.value));
        }
        let applied = store.write_cookies(&writes);
        for ((write, value), applied) in writes.into_iter().zip(values).zip(applied) {
            if applied {
                held.written.insert(write.slot, value);
            }
        }
    }

    /// Store HTTP response cookies for the next browser page, including deletion tombstones.
    pub(crate) fn absorb_http_response(&self, response_url: &str, headers: &HashMap<String, Vec<String>>) {
        self.absorb_response(response_url, headers, true);
    }

    /// Record the cookies of a bypass provider's response, which the HTTP store has not seen.
    pub(crate) fn absorb_bypass_response(&self, response_url: &str, headers: &HashMap<String, Vec<String>>) {
        self.absorb_response(response_url, headers, false);
    }

    fn absorb_response(&self, response_url: &str, headers: &HashMap<String, Vec<String>>, stored: bool) {
        self.forget(response_url, headers, stored);
        let Ok(url) = url::Url::parse(response_url) else { return };
        let Some(set) = headers.get("set-cookie") else { return };
        let mut held = self.lock();
        for raw in set {
            let Some(cookie) = browser_cookie_from_http(&url, raw) else {
                continue;
            };
            let slot = Slot::of(&cookie);
            if held
                .cookies
                .get(&slot)
                .is_some_and(|(_, current)| !invalidates(&cookie, current))
            {
                continue;
            }
            held.invalidated.remove(&slot);
            if stored {
                held.unsynced.remove(&slot);
                held.written
                    .insert(slot.store_slot(), Some(cookie.params.value.clone()));
            } else {
                held.pend(slot.clone(), cookie.clone(), false, None);
            }
            held.put(slot, cookie);
        }
    }

    /// Invalidate exactly the cookie slots changed by an HTTP response. ~keep
    #[cfg(test)]
    pub(crate) fn forget_set_without_browser(&self, response_url: &str, headers: &HashMap<String, Vec<String>>) {
        self.forget(response_url, headers, true);
    }

    /// `stored` says whether the HTTP store already has the response's cookies.
    fn forget(&self, response_url: &str, headers: &HashMap<String, Vec<String>>, stored: bool) {
        let Ok(url) = url::Url::parse(response_url) else { return };
        let Some(set) = headers.get("set-cookie") else { return };
        let mut held = self.lock();
        for raw in set {
            let Some(cookie) = invalidated_cookie(&url, raw) else {
                continue;
            };
            let slot = Slot::of(&cookie);
            if held
                .cookies
                .get(&slot)
                .is_some_and(|(_, current)| !invalidates(&cookie, current))
            {
                continue;
            }
            held.cookies.remove(&slot);
            if stored {
                held.unsynced.remove(&slot);
                held.written.insert(slot.store_slot(), None);
            } else {
                held.pend(slot.clone(), cookie.clone(), true, None);
            }
            held.invalidated.insert(slot, cookie);
        }
    }

    fn lock(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
fn store_browser_cookie(store: &crate::net::cookie::PolicyCookieStore, cookie: &BrowserCookie, deleted: bool) {
    let change = if deleted { Change::ResponseDeletion } else { Change::Set };
    store.write_cookies(&Vec::from_iter(browser_cookie_write(cookie, change)));
}

/// How a cookie changed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Set,
    /// Chrome took the deletion, so it has already refused one an insecure origin may not make.
    PageDeletion,
    /// A response's deletion, which the store still has to judge by the response's origin.
    ResponseDeletion,
}

/// The HTTP store write of `cookie`. It is admitted as a secure origin when the cookie is
/// `Secure` or Chrome records that a secure origin set it.
fn browser_cookie_write(cookie: &BrowserCookie, change: Change) -> Option<CookieWrite> {
    let params = &cookie.params;
    // ~keep HTTP has no top-level partition context; never widen a partitioned cookie.
    if params.partition_key.is_some() {
        return None;
    }
    let deleted = change != Change::Set;
    let secure_origin = params.secure == Some(true)
        || params.source_scheme == Some(CookieSourceScheme::Secure)
        || change == Change::PageDeletion;
    let domain = params.domain.as_deref().unwrap_or_default();
    let mut url = if let Some(source) = params.url.as_deref() {
        url::Url::parse(source).ok()?
    } else {
        let bare = domain.trim_start_matches('.');
        if bare.is_empty() {
            return None;
        }
        let scheme = if secure_origin { "https" } else { "http" };
        let host = if bare.contains(':') && !bare.starts_with('[') {
            format!("[{bare}]")
        } else {
            bare.to_owned()
        };
        let mut parsed = url::Url::parse(&format!("{scheme}://cookie.invalid/")).ok()?;
        parsed.set_host(Some(&host)).ok()?;
        parsed
    };
    if secure_origin && url.scheme() == "http" && !secure_cookie_source(&url) {
        let _ = url.set_scheme("https");
    }
    let mut raw = format!(
        "{}={}; Path={}",
        params.name,
        params.value,
        params.path.as_deref().unwrap_or("/")
    );
    if domain.starts_with('.') {
        raw.push_str(&format!("; Domain={domain}"));
    }
    if params.secure == Some(true) {
        raw.push_str("; Secure");
    }
    if params.http_only == Some(true) {
        raw.push_str("; HttpOnly");
    }
    if let Some(site) = &params.same_site {
        raw.push_str(&format!("; SameSite={}", site.as_ref()));
    }
    if deleted {
        raw.push_str("; Max-Age=0");
    } else if let Some(expiry) = &params.expires {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|time| time.as_secs_f64())
            .unwrap_or(0.0);
        raw.push_str(&format!("; Max-Age={:.0}", (*expiry.inner() - now).floor().max(0.0)));
    }
    Some(CookieWrite {
        slot: Slot::of(cookie).store_slot(),
        url,
        header: reqwest::header::HeaderValue::from_str(&raw).ok()?,
        expected: None,
    })
}

/// Merge only the cookies changed by a Chromiumoxide Auto render (new, modified, or deleted
/// relative to `before`) back into `store`, scoped to the rendered page's hosts (`requested`
/// and `final_url`). Unchanged cookies are untouched so their original HTTP-store metadata stays
/// intact; partitioned cookies are ignored. `seed` is what the render was given from `store`: a
/// cookie an external browser already held, a stored slot outside `seed`, and a slot another
/// request has written or deleted since the seed, are left alone.
pub(crate) fn sync_http_store_delta(
    store: &crate::net::cookie::PolicyCookieStore,
    seed: &[BrowserCookie],
    before: &[BrowserCookie],
    after: &[BrowserCookie],
    requested: &str,
    final_url: &str,
) {
    let hosts = cookie_hosts(requested, final_url);
    if hosts.is_empty() {
        return;
    }
    let identity = |cookie: &BrowserCookie| {
        let slot = Slot::of(cookie);
        (slot.store_slot(), slot)
    };
    let merge = plan_cookie_merge(seed, before, after, identity, |a, b| a.params == b.params);
    let seeded: HashMap<StoreSlot, &str> = seed
        .iter()
        .map(|cookie| (Slot::of(cookie).store_slot(), cookie.params.value.as_str()))
        .collect();
    let write = |cookie: &BrowserCookie, change: Change| {
        let mut write = browser_cookie_write(cookie, change)?;
        write.expected = Some(vec![seeded.get(&write.slot).map(|value| (*value).to_owned())]);
        Some(write)
    };
    let in_hosts = |cookie: &BrowserCookie| {
        Slot::of(cookie)
            .site
            .is_some_and(|domain| domain_in_hosts(&domain, &hosts))
    };

    // ~keep Deletions go first: the store keys a host-only and a domain cookie by one domain
    // ~keep string, so a later deletion would expire the cookie that replaced the deleted one.
    let deletions = merge.deletions.into_iter().map(|cookie| (cookie, Change::PageDeletion));
    let upserts = merge.upserts.into_iter().map(|cookie| (cookie, Change::Set));
    let writes: Vec<CookieWrite> = deletions
        .chain(upserts)
        .filter(|(cookie, _)| in_hosts(cookie))
        .filter_map(|(cookie, change)| write(cookie, change))
        .collect();
    store.write_cookies(&writes);
}

fn cookie_hosts(requested: &str, final_url: &str) -> Vec<String> {
    [requested, final_url]
        .into_iter()
        .filter_map(|raw| url::Url::parse(raw).ok())
        .filter_map(|url| url.host_str().map(str::to_ascii_lowercase))
        .collect()
}

fn domain_in_hosts(domain: &str, hosts: &[String]) -> bool {
    hosts.iter().any(|host| {
        if domain.starts_with('.') {
            let domain = domain.trim_start_matches('.').to_ascii_lowercase();
            host == &domain || host.strip_suffix(&domain).is_some_and(|prefix| prefix.ends_with('.'))
        } else {
            host.eq_ignore_ascii_case(domain)
        }
    })
}

fn browser_cookie_from_http(url: &url::Url, raw: &str) -> Option<BrowserCookie> {
    let parsed = cookie_store::Cookie::parse(raw, url).ok()?;
    if parsed.expires.is_expired() {
        return None;
    }
    let mut cookie = invalidated_cookie(url, raw)?;
    cookie.params.value = parsed.value().to_owned();
    cookie.params.path = Some(String::from(&parsed.path));
    cookie.params.expires = match &parsed.expires {
        cookie_store::CookieExpiration::AtUtc(expiry) => Some(TimeSinceEpoch::new(expiry.unix_timestamp() as f64)),
        cookie_store::CookieExpiration::SessionEnd => None,
    };
    cookie.params.secure = parsed.secure();
    cookie.params.http_only = parsed.http_only();
    cookie.params.same_site = parsed
        .same_site()
        .and_then(|site| serde_json::from_value(serde_json::Value::String(site.to_string())).ok());
    Some(cookie)
}

/// ~keep An expired parameter removes a retained context's old copy; ordinary crawl cookies
/// cannot express deletions because their absence does not mean a session cookie was deleted.
fn invalidated_cookie(url: &url::Url, raw: &str) -> Option<BrowserCookie> {
    let parsed = cookie_store::Cookie::parse(raw, url).ok()?;
    let name = parsed.name();
    if name.is_empty() || !accepted_cookie_change(url, name, raw) {
        return None;
    }
    let mut params = CookieParam::new(name, "");
    params.url = Some(url.to_string());
    params.path = Some(String::from(&parsed.path));
    params.expires = Some(TimeSinceEpoch::new(0.0));
    if let cookie_store::CookieDomain::Suffix(domain) = &parsed.domain {
        params.domain = crate::net::cookie::validate_cookie_domain(url.host_str()?, domain)
            .ok()?
            .map(|domain| format!(".{domain}"));
    }
    Some(BrowserCookie { params })
}

/// ~keep HTTP has no trusted Chrome partition key, and rejected cookie headers cannot delete
/// a retained cookie that Chrome itself would keep.
fn accepted_cookie_change(url: &url::Url, name: &str, raw: &str) -> bool {
    let attrs: Vec<_> = raw
        .split(';')
        .skip(1)
        .map(|part| {
            let (key, value) = part.trim().split_once('=').unwrap_or((part.trim(), ""));
            (key.trim(), value.trim())
        })
        .collect();
    let has = |name: &str| attrs.iter().any(|(key, _)| key.eq_ignore_ascii_case(name));
    if has("partitioned") || (has("secure") && !secure_cookie_source(url)) {
        return false;
    }
    let path = attrs
        .iter()
        .rev()
        .find(|(key, _)| key.eq_ignore_ascii_case("path"))
        .map(|(_, path)| *path);
    keeps_prefix_rules(name, has("secure"), has("domain"), path, has("httponly"))
}

/// Whether a cookie keeps the rules its name prefix sets, with the prefix matched without regard
/// to case. Chrome refuses one that does not.
fn keeps_prefix_rules(name: &str, secure: bool, has_domain: bool, path: Option<&str>, http_only: bool) -> bool {
    let has_prefix = |prefix: &str| {
        name.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    };
    if (has_prefix("__Secure-") || has_prefix("__Host-") || has_prefix("__Http-")) && !secure {
        return false;
    }
    if has_prefix("__Host-") && (has_domain || path != Some("/")) {
        return false;
    }
    !(has_prefix("__Http-") || has_prefix("__Host-Http-")) || http_only
}

fn secure_cookie_source(url: &url::Url) -> bool {
    url.scheme() == "https"
        || (url.scheme() == "http"
            && match url.host() {
                Some(url::Host::Domain(host)) => host == "localhost" || host.ends_with(".localhost"),
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                None => false,
            })
}

fn is_invalidated(cookie: &BrowserCookie) -> bool {
    cookie
        .params
        .expires
        .as_ref()
        .is_some_and(|expires| *expires.inner() == 0.0)
}

fn invalidates(change: &BrowserCookie, current: &BrowserCookie) -> bool {
    let source = change.params.url.as_deref().and_then(|url| url::Url::parse(url).ok());
    let secure_source = source.as_ref().is_some_and(secure_cookie_source);
    Slot::of(change) == Slot::of(current) && (current.params.secure != Some(true) || secure_source)
}

/// Convert every unexpired cookie in an HTTP [`PolicyCookieStore`](crate::net::cookie::PolicyCookieStore)
/// into CDP [`BrowserCookie`] parameters, preserving host-only vs domain scope and storage flags.
#[cfg(test)]
pub(crate) fn cookies_from_http_store(store: &crate::net::cookie::PolicyCookieStore) -> Vec<BrowserCookie> {
    store
        .unexpired_cookies()
        .into_iter()
        .filter_map(browser_cookie_from_stored)
        .collect()
}

/// Convert the unexpired cookies in `store` that a render of `url` may need into CDP
/// [`BrowserCookie`] parameters: those of the same registrable domain, whatever their host and
/// path, since the page's subrequests go to other paths and sibling hosts. Chrome applies each
/// cookie's own scope when it sends it. `Secure` cookies are given only for secure URLs
/// (`https`, or `http` on localhost/loopback).
pub(crate) fn cookies_from_http_store_for_url(
    store: &crate::net::cookie::PolicyCookieStore,
    url: &str,
) -> Vec<BrowserCookie> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Vec::new();
    };
    store
        .unexpired_cookies()
        .into_iter()
        .filter(|cookie| stored_cookie_is_for_site(cookie, &parsed))
        .filter_map(browser_cookie_from_stored)
        .collect()
}

/// ~keep An IP address or a host with no registrable domain is a site of its own, and the public
/// ~keep suffix list keeps tenants of a shared suffix (`github.io`) apart.
fn stored_cookie_is_for_site(cookie: &crate::net::cookie::StoredCookie, url: &url::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    let cookie_domain = cookie.domain.trim_start_matches('.').to_ascii_lowercase();
    if cookie_domain.is_empty() || (cookie.secure && !secure_cookie_source(url)) {
        return false;
    }
    if host == cookie_domain {
        return true;
    }
    if !matches!(url.host(), Some(url::Host::Domain(_))) {
        return false;
    }
    let under_domain_cookie = !cookie.host_only
        && host
            .strip_suffix(&cookie_domain)
            .is_some_and(|prefix| prefix.ends_with('.'));
    under_domain_cookie || psl::domain_str(&host).is_some_and(|site| psl::domain_str(&cookie_domain) == Some(site))
}

fn browser_cookie_from_stored(cookie: crate::net::cookie::StoredCookie) -> Option<BrowserCookie> {
    if cookie.name.is_empty() || cookie.domain.is_empty() {
        return None;
    }
    // ~keep The replay is one call, so a single cookie Chrome refuses would fail the whole render.
    if !keeps_prefix_rules(
        &cookie.name,
        cookie.secure,
        !cookie.host_only,
        Some(&cookie.path),
        cookie.http_only,
    ) {
        return None;
    }
    let (url, domain) = if cookie.host_only {
        let scheme = if cookie.secure { "https" } else { "http" };
        let mut parsed = url::Url::parse(&format!("{scheme}://cookie.invalid/")).ok()?;
        parsed.set_host(Some(&cookie.domain)).ok()?;
        parsed.set_path(&cookie.path);
        (Some(parsed.into()), None)
    } else {
        (None, Some(format!(".{}", cookie.domain.trim_start_matches('.'))))
    };
    let mut params = CookieParam::new(cookie.name, cookie.value);
    params.url = url;
    params.domain = domain;
    params.path = Some(cookie.path);
    params.secure = Some(cookie.secure);
    params.http_only = Some(cookie.http_only);
    params.same_site = cookie
        .same_site
        .and_then(|site| serde_json::from_value(serde_json::Value::String(site)).ok());
    params.expires = cookie.expires_unix_secs.map(|ts| TimeSinceEpoch::new(ts as f64));
    Some(BrowserCookie { params })
}

/// Seed the page with cookies carried over from a previous fetch.
///
/// ~keep Replay is one browser-scoped operation against the watched page's exact context. A
/// ~keep failure aborts the hop because continuing would silently turn an authenticated chain
/// ~keep into an unauthenticated request.
pub(super) async fn apply_prior_cookies(
    watch: &Watch,
    prior_cookies: Option<&[BrowserCookie]>,
) -> Result<(), CrawlError> {
    let Some(cookies) = prior_cookies else {
        return Ok(());
    };
    if cookies.is_empty() {
        return Ok(());
    }
    let mut replay = Vec::new();
    let current = if cookies.iter().any(is_invalidated) {
        page_cookies(watch).await?
    } else {
        Vec::new()
    };
    for cookie in cookies {
        if is_invalidated(cookie) {
            for held in current.iter().filter(|held| invalidates(cookie, held)) {
                let mut expired = held.params.clone();
                expired.expires = Some(TimeSinceEpoch::new(0.0));
                replay.push(expired);
            }
        } else {
            replay.push(cookie.params.clone());
        }
    }
    let (browser, browser_context_id) = watch.cookie_store()?;
    browser
        .execute(StorageSetCookiesParams {
            cookies: replay,
            browser_context_id,
        })
        .await
        .map_err(|error| CrawlError::browser_error(format!("failed to seed browser cookies: {error}")))?;
    Ok(())
}

/// Read the whole browser context's jar before its page is released. A URL-scoped
/// `Network.getCookies` would omit a cookie whose `Path` matches only the next hop. ~keep
pub(super) async fn page_cookies(watch: &Watch) -> Result<Vec<BrowserCookie>, CrawlError> {
    let (browser, browser_context_id) = watch.cookie_store()?;
    let response = browser
        .execute(StorageGetCookiesParams { browser_context_id })
        .await
        .map_err(|error| CrawlError::browser_error(format!("failed to read browser cookies: {error}")))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| CrawlError::browser_error(format!("system clock precedes Unix epoch: {error}")))?
        .as_secs_f64();
    Ok(response
        .result
        .cookies
        .into_iter()
        .filter_map(|cookie| browser_cookie(cookie, now))
        .collect())
}

/// Preserve a stored cookie as a CDP set-cookie parameter without reviving an expired cookie or
/// turning a host-only cookie into a domain cookie. ~keep
fn browser_cookie(cookie: Cookie, now: f64) -> Option<BrowserCookie> {
    if (!cookie.session && (!cookie.expires.is_finite() || cookie.expires <= now))
        || cookie.partition_key_opaque == Some(true)
    {
        return None;
    }
    let (url, domain) = if cookie.domain.starts_with('.') {
        (None, Some(cookie.domain.clone()))
    } else {
        (Some(host_only_cookie_url(&cookie)?), None)
    };
    Some(BrowserCookie {
        params: CookieParam {
            name: cookie.name,
            value: cookie.value,
            url,
            domain,
            path: Some(cookie.path),
            secure: Some(cookie.secure),
            http_only: Some(cookie.http_only),
            same_site: cookie.same_site,
            expires: (!cookie.session).then(|| TimeSinceEpoch::new(cookie.expires)),
            priority: Some(cookie.priority),
            same_party: None,
            source_scheme: Some(cookie.source_scheme),
            source_port: Some(cookie.source_port),
            partition_key: cookie.partition_key,
        },
    })
}

fn host_only_cookie_url(cookie: &Cookie) -> Option<String> {
    let scheme = match cookie.source_scheme {
        CookieSourceScheme::Secure => "https",
        CookieSourceScheme::NonSecure => "http",
        CookieSourceScheme::Unset if cookie.secure => "https",
        CookieSourceScheme::Unset => "http",
    };
    let mut url = url::Url::parse(&format!("{scheme}://cookie.invalid/")).ok()?;
    url.set_host(Some(&cookie.domain)).ok()?;
    if let Ok(port) = u16::try_from(cookie.source_port)
        && port != 0
    {
        url.set_port(Some(port)).ok()?;
    }
    url.set_path(&cookie.path);
    Some(url.into())
}

/// ~keep A store snapshot cannot identify same-value rewrites or deleted cookies. Comparing
/// after replay excludes profile/external cookies and copies inherited from earlier crawl pages.
pub(super) fn result_cookie_delta(
    before: &[BrowserCookie],
    after: &[BrowserCookie],
    requested: &str,
    final_url: &str,
) -> Vec<crate::types::CookieInfo> {
    let before: HashMap<_, _> = before.iter().map(|cookie| (Slot::of(cookie), &cookie.params)).collect();
    let hosts = cookie_hosts(requested, final_url);
    after
        .iter()
        .filter_map(|cookie| {
            let slot = Slot::of(cookie);
            if before.get(&slot).is_some_and(|params| **params == cookie.params) {
                return None;
            }
            let domain = slot.site?;
            domain_in_hosts(&domain, &hosts).then(|| {
                crate::types::CookieInfo {
                    name: cookie.params.name.clone(),
                    value: cookie.params.value.clone(),
                    domain: cookie.params.domain.clone(),
                    path: cookie.params.path.clone(),
                }
                .with_stored_scope(&domain, "/")
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
