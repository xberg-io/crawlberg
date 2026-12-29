---
status: proposed
date: 2026-12-28
decision-makers: ["Na’aman Hirschfeld"]
amends: ["0007"]
---

# Build the browser driver from its directory in this repository

## Context and Problem Statement

Sending headers with the handshake to `browser.endpoint` (#827) needs a change in the browser driver. ADR 0007
keeps Core on the registry driver 0.9.5, whose source is not in this repository, while the directory
`vendor/crawlberg-chromiumoxide` holds 0.10.

## Considered Options

* Core builds the driver directory by path, and requires its version from the registry when published.
* Publish a 0.9.6 from a copy of the 0.9 source.
* Keep the registry driver and relay the handshake through a local proxy in Core.

## Decision Outcome

Chosen option: "Core builds the driver directory by path", because one commit can change the driver and Core and
CI tests them together, and the publish workflow already publishes the driver before Core.

### Consequences

* Good, because a driver change needs no release of its own before Core can use it.
* Good, because the driver that CI tests is the one Core builds.
* Bad, because `PooledPage::page()` now returns the `Page` type of driver 0.10, which is a different type from that of
  0.9 for a caller that names it through its own dependency. This breaking change ships in 2.3.0.
* Bad, because the minimum Rust version of the driver, 1.88, now applies to Core's dependency, below Core's own 1.99.

### Confirmation

`scripts/ci/test_secure_fetcher_packaging.py` requires the path and the version of the driver manifest.
