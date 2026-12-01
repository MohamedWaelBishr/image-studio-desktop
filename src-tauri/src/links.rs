//! Where a navigation or `window.open` may go.
//!
//! The windows only ever show the local studio server. Anything on that origin
//! (plus the `about:` and same-origin `blob:` documents the studio creates, such
//! as the Slides audience view, which opens `about:blank` and writes into it) stays
//! in the app. Web links open in the system browser. Everything else is refused.

use url::Url;

/// Path prefix the shell page navigates to for "Show in folder". The host
/// intercepts it before any request is made, so the server never sees it.
pub const REVEAL_PREFIX: &str = "/__host/reveal/";

/// What to do with a URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Same origin as the studio server (or an `about:` / same-origin `blob:` document).
    App,
    /// A `data:` URL: fine inside a page, never as a new window.
    Data,
    /// An `http(s)` page elsewhere, or `mailto:`: hand it to the operating system.
    External,
    /// Anything else (`file:`, `javascript:`, custom schemes, cross-origin blobs).
    Blocked,
}

/// Classify `url` against the studio `origin` (`http://127.0.0.1:<port>`).
pub fn classify(url: &Url, origin: &Url) -> Target {
    match url.scheme() {
        "http" | "https" if same_origin(url, origin) => Target::App,
        "http" | "https" | "mailto" => Target::External,
        "about" => Target::App,
        "data" => Target::Data,
        // `blob:http://127.0.0.1:41807/<uuid>`: the origin is the inner URL's.
        "blob" => match Url::parse(url.path()) {
            Ok(inner) if same_origin(&inner, origin) => Target::App,
            _ => Target::Blocked,
        },
        _ => Target::Blocked,
    }
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.origin() == b.origin()
}

/// The download id in a same-origin `/__host/reveal/<id>` URL.
pub fn reveal_request(url: &Url, origin: &Url) -> Option<u64> {
    if !matches!(url.scheme(), "http" | "https") || !same_origin(url, origin) {
        return None;
    }
    url.path().strip_prefix(REVEAL_PREFIX)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).expect("valid test URL")
    }

    #[test]
    fn classifies_urls() {
        let origin = url("http://127.0.0.1:41807");
        assert_eq!(classify(&url("http://127.0.0.1:41807/plugins/x/app/index.html"), &origin), Target::App);
        assert_eq!(classify(&url("http://127.0.0.1:41807/__launch?token=a"), &origin), Target::App);
        assert_eq!(classify(&url("about:blank"), &origin), Target::App);
        assert_eq!(classify(&url("about:srcdoc"), &origin), Target::App);
        assert_eq!(classify(&url("blob:http://127.0.0.1:41807/5f0c"), &origin), Target::App);
        assert_eq!(classify(&url("blob:https://evil.example/5f0c"), &origin), Target::Blocked);
        assert_eq!(classify(&url("data:text/plain,hi"), &origin), Target::Data);
        // Another port or host name is another origin.
        assert_eq!(classify(&url("http://127.0.0.1:9999/"), &origin), Target::External);
        assert_eq!(classify(&url("http://localhost:41807/"), &origin), Target::External);
        assert_eq!(classify(&url("https://platform.openai.com/api-keys"), &origin), Target::External);
        assert_eq!(classify(&url("mailto:someone@example.com"), &origin), Target::External);
        assert_eq!(classify(&url("file:///etc/passwd"), &origin), Target::Blocked);
        assert_eq!(classify(&url("javascript:alert(1)"), &origin), Target::Blocked);
        assert_eq!(classify(&url("vscode://open"), &origin), Target::Blocked);
    }

    #[test]
    fn parses_reveal_requests() {
        let origin = url("http://127.0.0.1:41807");
        assert_eq!(reveal_request(&url("http://127.0.0.1:41807/__host/reveal/12"), &origin), Some(12));
        assert_eq!(reveal_request(&url("http://127.0.0.1:41807/__host/reveal/x"), &origin), None);
        assert_eq!(reveal_request(&url("http://127.0.0.1:41807/__host/reveal/"), &origin), None);
        assert_eq!(reveal_request(&url("http://evil.example/__host/reveal/1"), &origin), None);
        assert_eq!(reveal_request(&url("http://127.0.0.1:41807/other"), &origin), None);
    }
}
