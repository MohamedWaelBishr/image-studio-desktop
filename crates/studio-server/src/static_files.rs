//! The vendored web app (`app/`, served under `/plugins/dsh-gpt-image-playground/app`)
//! and the host shell page (`shell/`, served at `/` and `/shell/*`).
//!
//! Both folders are embedded with rust-embed; debug builds read them from disk,
//! so a rebuilt app or edited shell shows up without recompiling. Because a
//! debug lookup is blocking file IO, every lookup runs on the blocking pool.

use crate::http_util::error;
use crate::js;
use axum::body::Body;
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use rust_embed::RustEmbed;
use std::borrow::Cow;
use std::sync::LazyLock;
use studio_core::routes;

#[derive(RustEmbed)]
#[folder = "../../app"]
struct AppAssets;

#[derive(RustEmbed)]
#[folder = "../../shell"]
#[allow_missing = true]
struct ShellAssets;

/// `MIME_BY_EXTENSION` (index.js:54-73), else `application/octet-stream`.
pub fn mime_of(file: &str) -> &'static str {
    match js::extname(file).to_ascii_lowercase().as_str() {
        ".html" => "text/html; charset=utf-8",
        ".js" | ".mjs" => "text/javascript; charset=utf-8",
        ".css" => "text/css; charset=utf-8",
        ".json" | ".map" => "application/json; charset=utf-8",
        ".webmanifest" => "application/manifest+json; charset=utf-8",
        ".svg" => "image/svg+xml",
        ".png" => "image/png",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".webp" => "image/webp",
        ".gif" => "image/gif",
        ".woff" => "font/woff",
        ".woff2" => "font/woff2",
        ".ttf" => "font/ttf",
        ".otf" => "font/otf",
        ".wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// Content-hashed build assets (`name-abcdEFGH.js`) never change, so they may be cached forever.
static IMMUTABLE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"-[A-Za-z0-9_-]{8}\.(?:js|css|woff2?|ttf|otf|png|jpe?g|webp|svg)$").expect("valid regex"));

fn file_response(method: &Method, data: Cow<'static, [u8]>, content_type: &str, cache: &'static str) -> Response {
    let length = data.len();
    let body = if method == Method::HEAD { Body::empty() } else { Body::from(data) };
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if content_type.starts_with("text/html") {
        // Only our own pages may frame these (the shell frames the app);
        // another site cannot frame them to trick clicks inside the studio.
        headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("SAMEORIGIN"));
        headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("frame-ancestors 'self'"));
    }
    response
}

/// True when a decoded relative path must never reach the file lookup: `..`
/// (index.js:583), plus NUL and `:` so a Windows drive or stream name
/// (`C:\x`, `a.txt:stream`) can never be formed.
fn is_unsafe(rel: &str) -> bool {
    rel.contains("..") || rel.contains('\0') || rel.contains(':')
}

/// Look `name` up in an embedded folder off the async threads (a debug build
/// reads the file from disk).
async fn lookup<F>(name: String, get: F) -> Option<Cow<'static, [u8]>>
where
    F: FnOnce(&str) -> Option<rust_embed::EmbeddedFile> + Send + 'static,
{
    tokio::task::spawn_blocking(move || get(&name).map(|file| file.data)).await.ok().flatten()
}

/// One file of the web app. Debug builds only: `STUDIO_APP_DIR` serves the app from
/// another folder, read on every request, so the upgrade test in
/// `scripts/e2e-browser.mjs` can swap builds under one running origin. Release builds
/// always serve the embedded app.
fn app_file(name: &str) -> Option<Cow<'static, [u8]>> {
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("STUDIO_APP_DIR") {
        return std::fs::read(std::path::Path::new(&dir).join(name)).ok().map(Cow::Owned);
    }
    AppAssets::get(name).map(|file| file.data)
}

async fn lookup_app(name: String) -> Option<Cow<'static, [u8]>> {
    tokio::task::spawn_blocking(move || app_file(&name)).await.ok().flatten()
}

/// The `APP_ROUTE` handler (index.js:576-603): GET/HEAD only, SPA fallback for
/// extension-less paths, `..` refused.
pub async fn serve_app(method: &Method, raw_path: &str) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return error(405, "method not allowed");
    }
    let Ok(mut rel) = js::decode_uri_component(&raw_path[routes::APP.len().min(raw_path.len())..]) else {
        return error(404, "not found");
    };
    if rel.is_empty() || rel == "/" {
        rel = "/index.html".into();
    } else if rel.ends_with('/') {
        rel.push_str("index.html");
    }
    let safe = rel.trim_start_matches(['/', '\\']);
    if safe.is_empty() || is_unsafe(safe) {
        return error(404, "not found");
    }
    let (file, data) = match lookup_app(safe.to_string()).await {
        Some(data) => (safe.to_string(), data),
        None if js::extname(safe).is_empty() => match lookup_app("index.html".into()).await {
            Some(data) => ("index.html".to_string(), data),
            None => return error(404, "not found"),
        },
        None => return error(404, "not found"),
    };
    let cache = if IMMUTABLE.is_match(safe) { "public, max-age=31536000, immutable" } else { "no-store" };
    file_response(method, data, mime_of(&file), cache)
}

/// `/` (the shell's index.html), `/shell/*` and `/favicon.ico`.
pub async fn serve_shell(method: &Method, raw_path: &str) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return error(405, "method not allowed");
    }
    let rel = if raw_path == "/" || raw_path == "/shell" {
        "index.html".to_string()
    } else if raw_path == "/favicon.ico" {
        "favicon.ico".to_string()
    } else {
        // Only the first `/shell` goes: `/shell/shell/x` names `shell/x`, not `x`.
        let Ok(mut rel) = js::decode_uri_component(raw_path.strip_prefix("/shell").unwrap_or(raw_path)) else {
            return error(404, "not found");
        };
        if rel.ends_with('/') {
            rel.push_str("index.html");
        }
        rel.trim_start_matches(['/', '\\']).to_string()
    };
    if rel.is_empty() || is_unsafe(&rel) || rel.contains('\\') {
        return error(404, "not found");
    }
    let Some(data) = lookup(rel.clone(), ShellAssets::get).await else { return error(404, "not found") };
    let content_type = match mime_of(&rel) {
        "application/octet-stream" => mime_guess::from_path(&rel).first_raw().unwrap_or("application/octet-stream"),
        known => known,
    };
    file_response(method, data, content_type, "no-store")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_table() {
        assert_eq!(mime_of("a/b.JS"), "text/javascript; charset=utf-8");
        assert_eq!(mime_of("x.map"), "application/json; charset=utf-8");
        assert_eq!(mime_of("x.ico"), "application/octet-stream");
    }

    #[test]
    fn unsafe_relative_paths() {
        assert!(is_unsafe("assets/../x"));
        assert!(is_unsafe("C:\\Windows\\win.ini"));
        assert!(is_unsafe("C:/Windows/win.ini"));
        assert!(is_unsafe("index.html:stream"));
        assert!(is_unsafe("a\0b"));
        assert!(!is_unsafe("assets/App-DbfTVFnz.js"));
    }

    #[tokio::test]
    async fn drive_paths_are_refused() {
        for path in ["/C:%5CWindows%5Cwin.ini", "/C:/Windows/win.ini", "/index.html%00", "/index.html:x"] {
            let response = serve_app(&Method::GET, &format!("{}{path}", routes::APP)).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[test]
    fn immutable_names() {
        assert!(IMMUTABLE.is_match("assets/App-DbfTVFnz.js"));
        assert!(!IMMUTABLE.is_match("index.html"));
        assert!(!IMMUTABLE.is_match("sw.js"));
    }
}

#[cfg(test)]
mod header_tests {
    use super::*;

    #[test]
    fn pages_refuse_foreign_framing_and_all_files_are_nosniff() {
        let page = file_response(&Method::GET, Cow::Borrowed(b"<html>"), "text/html; charset=utf-8", "no-store");
        assert_eq!(page.headers()[header::X_FRAME_OPTIONS], "SAMEORIGIN");
        assert_eq!(page.headers()[header::CONTENT_SECURITY_POLICY], "frame-ancestors 'self'");
        assert_eq!(page.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        let script = file_response(&Method::GET, Cow::Borrowed(b"x"), "text/javascript; charset=utf-8", "no-store");
        assert!(script.headers().get(header::X_FRAME_OPTIONS).is_none());
        assert_eq!(script.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    }
}
