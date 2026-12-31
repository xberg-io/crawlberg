//! Every HTTP client must come from a `tls::client_builder`, which picks the certificate authorities.
//!
//! On Android a client built straight from reqwest uses the platform certificate verifier, which panics at the
//! first handshake because no binding initialises it (crawlberg#840). No CI leg runs on a device, so this reads
//! the sources instead.

use std::path::{Path, PathBuf};

const DIRECT: [&str; 4] = [
    "Client::builder()",
    "Client::new()",
    "Client::default()",
    "ClientBuilder::new()",
];

fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("readable source directory") {
        let path = entry.expect("readable entry").path();
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        if name.contains("test") || name == "tls.rs" {
            continue;
        }
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            found.push(path);
        }
    }
}

/// The lines before the file's inline test module.
fn production_lines(source: &str) -> impl Iterator<Item = &str> {
    source.lines().take_while(|line| {
        let line = line.trim_start_matches("pub(crate) ");
        !(line.starts_with("mod ") && line.contains("test") && line.ends_with('{'))
    })
}

#[test]
fn no_crate_builds_an_http_client_without_choosing_its_certificate_authorities() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for name in ["crawlberg", "crawlberg-browser", "crawlberg-bypass"] {
        rust_files(&crates.join(name).join("src"), &mut files);
    }
    assert!(files.len() > 100, "the scan found only {} source files", files.len());

    let mut direct = Vec::new();
    for file in &files {
        let source = std::fs::read_to_string(file).expect("readable source file");
        let mut wasm_item = false;
        for (index, line) in production_lines(&source).enumerate() {
            let code = line.trim_start();
            // ~keep wasm32 has no choice to make: the host's `fetch` does TLS. An item for it alone ends
            // ~keep at its closing brace in the first column.
            wasm_item = (wasm_item && line != "}") || code == "#[cfg(target_arch = \"wasm32\")]";
            let is_comment = code.starts_with("//");
            let is_wreq = code.contains("wreq::");
            if !wasm_item && !is_comment && !is_wreq && DIRECT.iter().any(|call| code.contains(call)) {
                direct.push(format!("{}:{}: {code}", file.display(), index + 1));
            }
        }
    }

    assert!(direct.is_empty(), "use `tls::client_builder()`:\n{}", direct.join("\n"));
}
