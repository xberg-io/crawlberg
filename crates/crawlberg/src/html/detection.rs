//! Content type detection (HTML, binary, PDF).

use super::media_type_essence;

/// Binary file extensions used to detect non-HTML content.
///
/// Covers every binary document format extractable downstream (kept in sync with
/// the xberg format registry). Text-based document formats (json, csv, md, xml, …)
/// are intentionally absent: they survive lossy UTF-8 decoding and are handled via
/// the regular page path.
static BINARY_EXTENSIONS: &[&str] = &[
    ".jpg", ".jpeg", ".png", ".gif", ".bmp", ".webp", ".svg", ".ico", ".tiff", ".tif", ".avif", ".heic", ".heics",
    ".heif", ".j2c", ".j2k", ".jp2", ".jpm", ".jpx", ".mj2", ".jb2", ".jbig2", ".pbm", ".pgm", ".ppm", ".pnm", ".mp4",
    ".avi", ".mov", ".wmv", ".flv", ".mkv", ".webm", ".mp3", ".wav", ".ogg", ".flac", ".aac", ".wma", ".m4a", ".mpeg",
    ".mpga", ".docx", ".docm", ".dotx", ".dot", ".dotm", ".doc", ".xlsx", ".xlsm", ".xlsb", ".xls", ".xla", ".xlam",
    ".xlt", ".xltx", ".pptx", ".pptm", ".potx", ".pot", ".potm", ".ppsx", ".ppt", ".odt", ".ods", ".odp", ".odg",
    ".key", ".numbers", ".pages", ".hwpx", ".hwp", ".epub", ".rtf", ".fb2", ".msg", ".pst", ".eml", ".dbf", ".zip",
    ".gz", ".tgz", ".tar", ".7z", ".rar", ".bz2", ".xz", ".zst", ".exe", ".dll", ".so", ".bin",
];

/// Prefixes (already lowercase) of the essence of a Content-Type that mark a response as binary.
///
/// Anchored at the start because these are whole type/subtype names.
const BINARY_CONTENT_TYPE_PREFIXES: &[&str] = &[
    "image/",
    "video/",
    "audio/",
    "message/",
    "application/octet-stream",
    "application/pdf",
    "application/msword",
    "application/rtf",
    "text/rtf",
];

/// Substrings (already lowercase) that mark a Content-Type as a binary document or archive.
///
/// These are matched anywhere in the essence because the formats they identify appear inside long vendor
/// types -- `application/vnd.openxmlformats-officedocument.wordprocessingml.document` and
/// `application/x-7z-compressed` among them -- rather than at a fixed position.
const BINARY_CONTENT_TYPE_MARKERS: &[&str] = &[
    "openxmlformats",
    "opendocument",
    "ms-excel",
    "ms-powerpoint",
    "ms-word",
    "ms-outlook",
    "iwork",
    "hwp",
    "epub",
    "fictionbook",
    "dbase",
    "x-dbf",
    "zip",
    "tar",
    "7z-compressed",
    "x-rar",
    "bzip",
    "x-xz",
    "zstd",
];

/// Tag-name prefixes (already lowercase) that mark `body` as HTML.
const HTML_TAG_PREFIXES: &[&str] = &[
    "<!doctype",
    "<html",
    "<head",
    "<body",
    "<div",
    "<p",
    "<h1",
    "<script",
    "<meta",
    "<link",
    "<!",
];

/// Case-insensitive ASCII prefix check that avoids allocating a lowercased copy of `haystack`.
fn starts_with_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

/// Case-insensitive ASCII substring check that avoids allocating a lowercased copy of `haystack`.
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return true;
    }
    needle.len() <= haystack.len() && haystack.windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle))
}

/// Check whether content appears to be HTML based on Content-Type header or body content.
///
/// HTML tag names are ASCII, so only a byte-wise ASCII case fold is needed here — lowercasing
/// the whole (potentially multi-megabyte) `body` via `str::to_lowercase` for a handful of short
/// prefix/substring checks was wasted work on large pages.
pub(crate) fn is_html_content(content_type: &str, body: &str) -> bool {
    is_html_type(&media_type_essence(content_type))
        || is_html_body(body)
        || (content_type.trim().is_empty() && starts_with_tag(body))
}

/// Whether `essence`, the essence of a media type, names HTML: `text/html`, `application/xhtml+xml`.
fn is_html_type(essence: &str) -> bool {
    essence.contains("html")
}

/// Whether `content_type` can be rendered as HTML by a browser: an HTML media type
/// (`text/html`, `application/xhtml+xml`), or an absent Content-Type header (which
/// browsers sniff). Explicit non-HTML types such as `application/json` or `text/plain`
/// return `false` even if their body looks like markup.
#[cfg(all(
    not(target_arch = "wasm32"),
    any(test, feature = "browser-chromiumoxide", feature = "browser-native")
))]
pub(crate) fn is_browser_renderable_content_type(content_type: &str) -> bool {
    let essence = media_type_essence(content_type);
    essence.is_empty() || is_html_type(&essence)
}

/// Whether `body` starts as an HTML document or fragment does.
fn is_html_body(body: &str) -> bool {
    let trimmed = body.trim_start();
    if !trimmed.starts_with('<') {
        return false;
    }
    if starts_with_ignore_ascii_case(trimmed, "<?xml") && !contains_ignore_ascii_case(trimmed, "<html") {
        return false;
    }
    HTML_TAG_PREFIXES
        .iter()
        .any(|prefix| starts_with_ignore_ascii_case(trimmed, prefix))
}

/// A headerless fragment starts with a tag, rather than plain text or an XML declaration.
fn starts_with_tag(body: &str) -> bool {
    let Some(tag) = body.trim_start().strip_prefix('<') else {
        return false;
    };
    let Some(first) = tag.as_bytes().first() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && tag
            .find(|c: char| c.is_ascii_whitespace() || matches!(c, '>' | '/'))
            .is_some()
}

/// Check whether a response is a page: HTML, or a type that says it is text.
///
/// ~keep A page is what a caller reads as Markdown, so a page that cannot be converted is an
/// ~keep error. HTML is what [`is_html_content`] says it is, so a body that starts as HTML is a
/// ~keep page whatever type it is served with: its links and metadata are read as those of a page.
/// ~keep A response of any other type that the binary lists do not name
/// ~keep (`application/java-archive`, `font/woff2`, `application/json`) with a body that is not
/// ~keep HTML is not a page: the converter is still given its body, and when the converter refuses
/// ~keep that body the response has no Markdown and is not an error.
///
/// ~keep The type is read once, as its essence: a media type has no case, and its parameters do
/// ~keep not say what the content is.
pub(crate) fn is_page_content(content_type: &str, body: &str) -> bool {
    let essence = media_type_essence(content_type);
    is_html_type(&essence)
        || essence.starts_with("text/")
        || is_html_body(body)
        || (essence.is_empty() && starts_with_tag(body))
}

/// Check whether a Content-Type header indicates binary content.
///
/// ~keep These are the "built-in defaults" `CrawlConfig.document_mime_types` refers to.
/// This function only decides `is_binary`/markdown-skip classification; it does not
/// gate document *downloading* — a non-empty `document_mime_types` allowlist governs
/// that decision independently in `document::build_downloaded_document`.
///
/// ~keep The lists are matched against the essence of the type: a parameter that happens to hold
/// ~keep a marker (`text/plain; name=startup.txt` holds `tar`) does not make a response binary.
pub(crate) fn is_binary_content_type(ct: &str) -> bool {
    let essence = media_type_essence(ct);
    BINARY_CONTENT_TYPE_PREFIXES
        .iter()
        .any(|prefix| essence.starts_with(prefix))
        || BINARY_CONTENT_TYPE_MARKERS
            .iter()
            .any(|marker| essence.contains(marker))
}

/// Check whether a URL has a binary file extension.
pub(crate) fn is_binary_url(url: &str) -> bool {
    let lower = url.to_lowercase();
    let path = lower.split('?').next().unwrap_or(&lower);
    let path = path.split('#').next().unwrap_or(path);
    BINARY_EXTENSIONS.iter().any(|ext| path.ends_with(ext))
}

/// Check whether content is a PDF based on Content-Type or body magic bytes.
pub(crate) fn is_pdf_content(ct: &str, body: &str) -> bool {
    media_type_essence(ct).contains("application/pdf") || body.starts_with("%PDF")
}

/// Check whether a URL has a `.pdf` extension.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn is_pdf_url(url: &str) -> bool {
    let lower = url.to_lowercase();
    let path = lower.split('?').next().unwrap_or(&lower);
    let path = path.split('#').next().unwrap_or(path);
    path.ends_with(".pdf")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Characterization cases for `is_html_content`, captured before the
    /// full-body-lowercase optimization so the refactor can be proven
    /// behavior-preserving by re-running this exact table.
    fn is_html_content_cases() -> Vec<(&'static str, &'static str, bool)> {
        vec![
            ("text/html", "", true),
            ("TEXT/HTML", "", true),
            ("Text/Html; Charset=UTF-8", "", true),
            ("APPLICATION/XHTML+XML", "", true),
            ("Application/Xhtml+Xml ; charset=utf-8", "", true),
            ("\t text/html \t", "", true),
            // ~keep A parameter is not the type: a file name that ends in `.html` names no HTML.
            ("text/plain; name=page.html", "", false),
            ("application/json", "not html at all", false),
            ("", "<!DOCTYPE html><html></html>", true),
            ("", "<!doctype html><html></html>", true),
            ("", "  \n\t<HTML><body>x</body></html>", true),
            ("", "<HeAd><title>t</title></head>", true),
            ("", "<BODY>text</BODY>", true),
            ("", "<div>x</div>", true),
            ("", "<DIV>x</div>", true),
            ("", "<p>paragraph</p>", true),
            ("", "<H1>Title</h1>", true),
            ("", "<script>var x = 1;</script>", true),
            ("", "<META charset=\"utf-8\">", true),
            ("", "<LINK rel=\"stylesheet\" href=\"a.css\">", true),
            ("", "<!-- a comment -->", true),
            // ~keep The trimmed body always starts with "<?xml", which never matches any of
            // the recognized prefixes below, so this is false regardless of whether "<html"
            // appears later — verified against the pre-optimization implementation.
            ("", "<?xml version=\"1.0\"?><html><body/></html>", false),
            ("", "<?xml version=\"1.0\"?><rss><channel/></rss>", false),
            ("", "<?XML version=\"1.0\"?><feed></feed>", false),
            ("", "not starting with a tag at all", false),
            ("", "<unknown-tag>x</unknown-tag>", true),
            ("", "", false),
            ("", "   ", false),
        ]
    }

    #[test]
    fn is_html_content_matches_characterized_cases() {
        for (content_type, body, expected) in is_html_content_cases() {
            assert_eq!(
                is_html_content(content_type, body),
                expected,
                "is_html_content({content_type:?}, {body:?}) expected {expected}"
            );
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn is_browser_renderable_content_type_rejects_explicit_non_html_types() {
        for (content_type, expected) in [
            ("text/html", true),
            ("TEXT/HTML; charset=utf-8", true),
            ("application/xhtml+xml", true),
            ("", true),
            ("   ", true),
            ("application/json", false),
            ("text/plain", false),
            ("text/plain; name=page.html", false),
            ("application/xml", false),
            ("application/javascript", false),
            ("application/pdf", false),
        ] {
            assert_eq!(
                is_browser_renderable_content_type(content_type),
                expected,
                "is_browser_renderable_content_type({content_type:?}) expected {expected}"
            );
        }
    }

    #[test]
    fn a_page_is_html_or_a_type_that_says_it_is_text() {
        for (content_type, body, expected) in [
            ("text/html; charset=utf-8", "PK\u{3}\u{4}", true),
            ("application/xhtml+xml", "", true),
            ("text/plain", "PK\u{3}\u{4}", true),
            (" Text/Markdown", "# title", true),
            ("APPLICATION/XHTML+XML", "PK\u{3}\u{4}", true),
            ("Application/Xhtml+Xml; Charset=UTF-8", "PK\u{3}\u{4}", true),
            ("TEXT/PLAIN ; charset=utf-8", "PK\u{3}\u{4}", true),
            ("", "<p>sniffed as HTML</p>", true),
            ("application/json", "<!doctype html><p>HTML served as JSON</p>", true),
            ("application/octet-stream; name=text/plain", "PK\u{3}\u{4}", false),
            ("application/java-archive", "PK\u{3}\u{4}", false),
            ("font/woff2", "PK\u{3}\u{4}", false),
            ("application/json", "{}", false),
            ("application/x-text/", "", false),
            ("", "PK\u{3}\u{4}", false),
        ] {
            assert_eq!(
                is_page_content(content_type, body),
                expected,
                "is_page_content({content_type:?}, {body:?}) expected {expected}"
            );
        }
    }

    #[test]
    fn is_html_content_handles_a_large_non_html_body_without_panicking() {
        let body = format!("<{}", "x".repeat(200_000));
        assert!(
            !is_html_content("", &body),
            "a large body starting with an unrecognized tag must not be classified as HTML"
        );
    }

    #[test]
    fn office_and_archive_content_types_are_binary() {
        for ct in [
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            "application/vnd.oasis.opendocument.text",
            "application/msword",
            "application/vnd.ms-excel",
            "application/vnd.ms-powerpoint",
            "application/vnd.ms-outlook",
            "application/haansofthwpx",
            "application/x-hwp",
            "application/epub+zip",
            "application/vnd.epub+zip",
            "application/x-iwork-keynote-sffkey",
            "application/rtf",
            "application/zip",
            "application/x-zip-compressed",
            "application/gzip",
            "application/x-tar",
            "application/x-7z-compressed",
            "message/rfc822",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document; charset=binary",
        ] {
            assert!(is_binary_content_type(ct), "expected binary: {ct}");
        }
    }

    #[test]
    fn text_and_html_content_types_are_not_binary() {
        for ct in [
            "text/html",
            "application/json",
            "text/csv",
            "text/plain",
            "application/xml",
            "text/markdown",
        ] {
            assert!(!is_binary_content_type(ct), "expected non-binary: {ct}");
        }
    }

    #[test]
    fn a_binary_format_named_only_in_a_parameter_is_not_a_binary_type() {
        for ct in [
            "text/plain; name=startup.txt",
            "text/plain; name=archive.zip",
            "text/html; charset=utf-8; title=image/png",
        ] {
            assert!(!is_binary_content_type(ct), "a parameter is not the type: {ct}");
        }
        for ct in ["Application/X-Tar; name=notes.txt", " APPLICATION/ZIP ;x=1"] {
            assert!(is_binary_content_type(ct), "the type has no case: {ct}");
        }
    }

    #[test]
    fn a_pdf_named_only_in_a_parameter_is_not_a_pdf_type() {
        assert!(
            !is_pdf_content("text/plain; name=application/pdf", "plain text"),
            "a parameter is not the type"
        );
        assert!(
            is_pdf_content("Application/PDF; charset=binary", ""),
            "the type has no case"
        );
        assert!(is_pdf_content("text/plain", "%PDF-1.7"), "the body decides too");
    }

    #[test]
    fn office_and_archive_urls_are_binary() {
        for url in [
            "https://example.com/report.docx",
            "https://example.com/sheet.xlsx",
            "https://example.com/deck.pptx",
            "https://example.com/doc.odt",
            "https://example.com/book.epub",
            "https://example.com/file.hwpx",
            "https://example.com/archive.zip?token=abc",
            "https://example.com/data.tar.gz#frag",
        ] {
            assert!(is_binary_url(url), "expected binary url: {url}");
        }
    }
}
