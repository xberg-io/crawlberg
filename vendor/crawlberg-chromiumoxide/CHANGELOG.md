# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- On Android, connecting to an `https://` address returns an error instead of panicking in the platform's
  certificate verifier, and the `json/version` lookup of an `http://` address follows no redirect.

## [0.10.1]

### Added

- `Browser::connect_with_headers` adds headers to the WebSocket handshake with a running browser, and
  `Browser::open_websocket` opens a second client of the same browser with them. The handshake follows no
  redirect, puts no header value in a log record, and needs a `ws://` or `wss://` address.

### Fixed

- A `wss://` address connects over TLS, with or without headers, and the platform's verifier checks the
  certificate and the host name. The client was built without TLS. It is refused on Android.

## [0.9.5] - 2026-10-27

### Fixed

- Refuse `Child::kill`, `start_kill`, `wait`, and `try_wait` in a process that did not spawn the child,
  preserving the original owner's process and wait status.

## [0.9.4] - 2026-10-21

### Changed

- Require libc 0.2.191 or newer to retain iOS Mach APIs, and upgrade base64 to 0.23.

### Fixed

- Keep a snap entry point unresolved when `/usr/bin/snap` links to `/usr/lib/snapd/snapd` (snapd 2.77).

## [0.9.3]

### Added

- Add `conn::parse_message`, the reader of the connection, for a caller that reads a protocol
  socket of its own
- Add `Browser::launch_with` to start the child process through a function of the caller
- Add `BrowserConfig::command` and `async_process::Command::kill_on_drop`, for a caller that stops
  the browser process family itself
- Add `async_process::ProcessTree` and `Child::tree`. On Windows the browser process starts in a
  job object that ends it and every process it started when the launching process ends

### Changed

- The browser process gets the null device as its standard input
- On Windows a launch fails when the browser process cannot join its job object
- Only the process that spawned the browser waits for it or ends it. In a process forked from
  that one, `Browser::get_mut_child`, `wait`, `try_wait` and `kill` answer as for a connected
  browser, and a dropped `Browser` leaves the browser process running. `Child::spawned_here`
  tells the two apart
- A dropped `Browser` no longer warns that the runtime kills the browser process when the caller
  asked for no kill on drop. `Child::killed_on_drop` tells which was asked

### Fixed

- Accept current Chrome network-policy field names while preserving the legacy typed event API
- Recognize terminal WebSocket and pipe closure after owned-process termination; preserve
  diagnostics for active, borrowed and nonterminal failures; child connections share the
  matching browser generation’s terminal-close classification

- Browser-level events are passed to their listeners when the browser has no target left

## [0.9.1] 2026-02-25

### Fixed

- Invalid import when using zip0

## [0.9.0] 2026-02-20

### Breaking Changes

- Removed async-std support

### Changed

- Updated edition to 2024
- Bump fetcher chromium to `r1585606`
- Bump CDP to `r1566079`
- Use a struct `Arg` for arguments to combine flags automatically
- Browser process no longer inherits stdout
- Update `reqwest` to v0.13
- Update `thiserror` to v2
- Update `heck` to v0.5
- Add support for `zip` v8 and make it default

### Added

- Add `add_init_script` to `Page` for scripts before navigation
- Add `click_with` to `Page` and `Element` for custom click behavior

## [0.8.0] 2025-11-28

### Breaking Changes

Due to the support of new browsers in the fetcher, we changed the API.
The changes are mainly related to how you can request a specific version of the browser.
Previously you could only request a chromium revision, now we support chrome versions, channel and milestone.

```rust
BrowserFetcherOptions::builder()
  .with_kind(BrowserKind::Chrome)
  .with_version(BrowserVersion::Channel(Channel::Beta))
  .build()
```

We also change the output format of the `fetch`. It is now called a `BrowserFetcherInstallation`
and contains a `BuildInfo`. We garantee that at least the version or revision will be present
in that struct, but not always both.

```rust
let installation = chromiumoxide_fetcher::BrowserFetcher::new(options).fetch().await?;
println!("Executable path: {}", installation.executable_path.display());
```

Finally, we switched the async runtime tokio by default. We will remove for support for async-std in the next release.
If you want to part of the discussion on other runtime support, see [#273](https://github.com/mattsse/chromiumoxide/issues/273).

### Changed

- Bumped MSRV to 1.85 to support edition 2024
- Update `async-tungstenite` to 0.32.0
- Update `which` to 8.0.0
- Replace `winreg` by `windows-registry`
- Updated PDL to r1519099 (Chromium 142.0.7431.0)
- Updated fetcher to r1520176 (Chromium 142.0.7435.0)
- Fetch now supports `Chrome for testing` and `Chrome Headless Shell`
- Now uses tokio by default

### Added

- Add option to disable automation detection
- Expose the `cmd` module for access to `CommandChain`

### Fixed

- Fixed typo in feature `_fetcher-rustls-tokio`
- More resilient message parsing, it should now not crash on unknown events coming from the browser
- Extensions should only be disabled when no extensions are provided

[Unreleased]: https://github.com/mattsse/chromiumoxide/compare/v0.7.0...HEAD
