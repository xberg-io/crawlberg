# Test-only TLS material

These files are self-generated and are read only by tests: the `tls_tests` module of `src/conn.rs` and
`crates/crawlberg/tests/test_browser_endpoint_headers.rs`. They protect
nothing and are excluded from the published crate (`exclude` in `Cargo.toml`).

- `ca.der`: a throwaway certificate authority. Its private key was discarded, and no trust store holds it.
- `server.der`: a certificate for `127.0.0.1` that the authority signed.
- `server-key.der`: the private key of `server.der`, committed on purpose.

To replace them, generate a new authority and server pair and commit the three files together.
