---
status: accepted
date: 2026-12-07
decision-makers: ["Na’aman Hirschfeld"]
---

# Bound the 2.0.0 breaking set

## Context and Problem Statement

crawlberg 2.0.0 is the first major release since 1.9. A full audit of the public API found far more breaking
changes than the accumulated deprecations: an SSRF configuration rework, a payload representation migration,
result-type reshaping, typed errors and config renames, among others. Shipping all of it in one release would
couple independent design decisions and multiply the blast radius across every generated language binding.
Which breaking changes ship in 2.0.0, and which are deferred?

## Decision Drivers

* The three items deprecated since 1.9 have to be removed in the next major; there will not be another chance
  without waiting for 3.0.
* 2.0.0 rides the liter-llm 3.0 / alef regeneration train, so every language fixture has to be regenerated and
  re-verified once for this release regardless of how many core changes it carries.
* Each deferred item needs its own design decision, and several interact (SSRF defaults, payload ownership,
  result unification), so folding them together would hide the reasoning and make review intractable.
* The release has to stay reviewable and reversible: a bounded set can be validated language by language,
  while a full audit cannot fail independently.

## Considered Options

* Ship only the 1.9 deprecation removals.
* Ship the full API audit, including the SSRF rework and the payload migration.
* Ship a bounded breaking set and defer the rest to follow-up records.

## Decision Outcome

Chosen option: "Ship a bounded breaking set and defer the rest to follow-up records", because it removes the
deprecations that cannot wait, fixes the cheap semver traps found in the audit, and keeps the regeneration
blast radius bounded while each deferred design decision gets its own record.

### In scope for 2.0.0

1. Remove the three items deprecated since 1.9: `CrawlResult.normalized_urls` (always empty),
   `BrowserProfile::chrome_args` (replaced by the public `user_data_dir`) and
   `NativeBrowserConfig.proxy_url` (replaced by `proxy: Option<UpstreamProxy>`). All three live inside the
   generated bindings, so this item needs no binding regeneration.
2. Feature cleanup: remove the `interact` alias (a pure alias for `browser` with no `cfg(feature = "interact")`
   in library source) and the empty `native-runtime` marker; fold `otel` into `ai`; delete the unused, published
   `crawlberg-bindings-common` crate, which has no dependents.
3. Mark the extensible public enums and `http::HttpResponse` `#[non_exhaustive]`, so adding a variant or field
   stops being breaking. Binding-visible structs stay exhaustive because alef emits struct literals for them.
4. `CrawlEvent::Page` carries `Arc<CrawlPageResult>` instead of a cloned page, so streaming a page costs a
   refcount instead of a full copy.
5. `CrawlEngine::crawl_stream` returns an opaque stream type instead of
   `tokio_stream::wrappers::ReceiverStream`, so a tokio-stream bump is not semver-visible; remove the
   unimplemented `Decision::RotateProxy`; collapse the duplicate `http::BrowserExtras` onto `types::BrowserExtras`.

### Out of scope for 2.0.0

The following are deferred and must not be implemented as part of this release:

* SSRF configuration rework: removing `ssrf_deny_private_explicit`, `SsrfPolicy.deny_private: Option<bool>`,
  dropping `SsrfPolicy.max_redirects`, and removing environment reads from `Default`.
* `Arc<str>`/`Bytes` payload migration and opt-in HTML retention.
* Reshaping `MapResult`/`SitemapUrl`.
* `ScrapeResult`/`CrawlPageResult` unification.
* Typed `CrawlError` in results and batch items.
* Aligning configuration names with liter-llm 3.0.
* Third-party type hiding beyond `crawl_stream` (`chromiumoxide`, `rmcp`, opentelemetry semconv re-exports).
* `CrawlConfig` field privatization.

Each deferred item is recorded as follow-up work, ideally as its own ADR, before it is scheduled.

### Consequences

* Good, because the 1.9 deprecations are removed on schedule and the cheap semver traps are fixed while the
  regeneration train is already running.
* Good, because the release remains reviewable: each language binding can be regenerated and verified against a
  bounded diff.
* Good, because each deferred item keeps its own decision record and design review.
* Bad, because 2.0.0 leaves known breaking changes (SSRF defaults, payload ownership, result shape) for a
  later major, so the public surface carries two inconsistent generations in the meantime.
* Bad, because users who would have accepted the larger migration have to repeat it in 3.0.

### Confirmation

`adrlint lint` and `adrlint lock --check` validate the record. The in-scope removals are observable in the
crates the audit names: `crates/crawlberg/src/types/results.rs` (`normalized_urls`),
`crates/crawlberg/src/browser_profile.rs` (`chrome_args`),
`crates/crawlberg-browser/src/adapter/mod.rs` (`proxy_url`), `crates/crawlberg/Cargo.toml` (features),
`crates/crawlberg-bindings-common/` (crate), `crates/crawlberg/src/types/discovery.rs` (`CrawlEvent::Page`),
`crates/crawlberg/src/engine/batch.rs` (`crawl_stream` return type),
`crates/crawlberg/src/types/antibot.rs` (`Decision::RotateProxy`) and
`crates/crawlberg/src/http.rs` (`BrowserExtras`). The 2.0.0 release check is a full alef regeneration plus the
e2e suites per language; a deferred item appearing in that diff means this record was not followed.

## Pros and Cons of the Options

### Ship only the 1.9 deprecation removals

* Good, because the smallest possible 2.0.0 diff.
* Bad, because the audit's cheap semver fixes (`#[non_exhaustive]`, opaque stream, duplicate type) would wait
  for another major despite being low-risk.
* Bad, because `CrawlEvent::Page` keeps copying every streamed page.

### Ship the full API audit

* Good, because the public surface becomes internally consistent in one release.
* Bad, because the SSRF and payload decisions need their own design review and cannot be validated as one
  change.
* Bad, because the binding regeneration diff would mix independent changes, making per-language verification
  and bisection impractical.

### Ship a bounded breaking set and defer the rest

* Good, because deprecations ship while the coordinated regeneration is already happening.
* Good, because every deferred item gets an explicit follow-up record.
* Bad, because the 2.0.0 surface is intentionally not the final shape.

## More Information

* [MADR](https://adr.github.io/madr/)
