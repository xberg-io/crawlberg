---
status: proposed
date: 2026-12-31
decision-makers: ["Na'aman Hirschfeld"]
---

# Trust bundled root certificates on Android

## Context and Problem Statement

reqwest and the browser's egress proxy check certificates with `rustls-platform-verifier`. On Android it panics at
the first handshake unless the application initialised it with a `Context` and put its Kotlin class on the class
path. No crawlberg binding does either (#840), so every HTTPS request from an Android package would panic.

## Considered Options

* Trust the Mozilla root certificates bundled by `webpki-root-certs` on Android
* Initialise the platform verifier from the bindings
* Refuse HTTPS on Android

## Decision Outcome

Chosen option: "Trust the Mozilla root certificates bundled by `webpki-root-certs` on Android", because it needs no
JNI entry point, no Java class and no change to a generated package, so it covers the Kotlin, Dart, C and Rust users
of an Android build alike.

### Consequences

* Good, because HTTPS works on Android without any set-up by the application.
* Good, because a certificate that the bundled roots do not cover is still refused.
* Bad, because a certificate authority that the user or an administrator installed on the device is not trusted.
* Bad, because a root that the device distrusts stays trusted until crawlberg ships a newer bundle, and no
  revocation is checked.
* The `ai` feature's LLM client is built by `liter-llm` and is not covered; no Android package enables it.
* The browser driver does not use the bundled roots. On Android it refuses a `wss://` address and, for a
  `BrowserPool`'s `browser_endpoint`, an `https://` one, and its `json/version` lookup follows no redirect.

### Confirmation

`crates/crawlberg/tests/test_android_tls_clients.rs` fails for an HTTP client that does not come from
`tls::client_builder` or the driver's `browser::tls`, in the crawlberg crates and the browser driver. The `net::tls`
and driver `browser::tls` tests check the Android set-up on the host; no test runs on a device.
