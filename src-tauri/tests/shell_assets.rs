//! The shell page as the real studio server serves it: every stylesheet, script
//! and frame the page references must load from the server's own routes
//! (`/`, `/shell/*`, the app under `/plugins/.../app/`), with no session cookie,
//! exactly like the window's first load after `/__launch`.

use std::time::Duration;

use studio_core::Paths;
use studio_server::ServerConfig;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// A plain HTTP/1.1 GET without cookies. Returns (status, content-type, body).
async fn get(port: u16, path: &str) -> (u16, String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.expect("connect");
    let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.expect("send");
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw)).await.expect("response in time").expect("read");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head.split_whitespace().nth(1).and_then(|code| code.parse().ok()).unwrap_or(0);
    let content_type = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.trim().to_owned())
        .unwrap_or_default();
    (status, content_type, body.to_owned())
}

/// Values of `attr="..."` in `html`, in order.
fn attribute_values(html: &str, attr: &str) -> Vec<String> {
    let needle = format!(" {attr}=\"");
    let mut values = Vec::new();
    let mut rest = html;
    while let Some(at) = rest.find(&needle) {
        rest = &rest[at + needle.len()..];
        if let Some(end) = rest.find('"') {
            values.push(rest[..end].to_owned());
            rest = &rest[end..];
        }
    }
    values
}

/// Resolve `reference` the way the browser does for a page at `/`.
fn resolve(reference: &str) -> String {
    if reference.starts_with('/') {
        reference.to_owned()
    } else {
        format!("/{reference}")
    }
}

#[tokio::test]
async fn every_asset_the_shell_references_is_served() {
    let data = tempfile::tempdir().expect("temp dir");
    let config = ServerConfig {
        paths: Paths::new(data.path()),
        port: 0,
        version: "0.0.0-test".into(),
        require_session: true,
    };
    let server = studio_server::start(config).await.expect("server starts");
    let port = server.addr.port();

    let (status, content_type, page) = get(port, "/").await;
    assert_eq!(status, 200, "GET / serves the shell");
    assert!(content_type.starts_with("text/html"), "shell is HTML, got {content_type}");
    assert!(page.contains("id=\"settings\""), "GET / is the shell page");

    let mut checked = 0;
    for reference in attribute_values(&page, "href").into_iter().chain(attribute_values(&page, "src")) {
        if reference.starts_with('#') || reference.contains("://") {
            continue;
        }
        let path = resolve(&reference);
        let (status, content_type, _) = get(port, &path).await;
        assert_eq!(status, 200, "{reference} (requested as {path}) must be served without a session");
        let expected = match path.rsplit('.').next() {
            Some("css") => "text/css",
            Some("js") => "text/javascript",
            Some("html") => "text/html",
            Some("svg") => "image/svg+xml",
            _ => "",
        };
        assert!(content_type.starts_with(expected), "{path}: content type {content_type}, expected {expected}");
        checked += 1;
    }
    assert!(checked >= 4, "the shell references its stylesheets, script, icon and the studio frame");

    server.shutdown.cancel();
}
