//! Same-origin proxy to the user's real API (port of index.js:605-667).
//!
//! Unlike the plugin, request and response bodies are streamed instead of
//! buffered, so large uploads and downloads do not sit in memory. Dropping the
//! response (client gone) drops the upstream request with it.

use crate::http_util::{json, reqwest_message, MAX_BODY_BYTES};
use crate::js;
use crate::security::SESSION_COOKIE;
use crate::state::AppState;
use axum::body::Body;
use axum::http::{header, HeaderName, HeaderValue, Method, Request};
use axum::response::Response;
use futures::StreamExt;
use serde_json::{json, Map, Value};
use std::time::Duration;
use studio_core::{routes, StudioError};

/// The proxy's overall timeout (connect to last response byte).
const PROXY_TIMEOUT: Duration = Duration::from_secs(900);

/// Request headers never forwarded: the plugin's list plus hop-by-hop headers
/// (Node's fetch refuses those itself).
const SKIP_REQUEST: [&str; 12] = [
    "host",
    "connection",
    "content-length",
    "accept-encoding",
    "origin",
    "referer",
    "transfer-encoding",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "proxy-connection",
];

/// Response headers passed back as they are. The proxy answers on the studio
/// origin, so an upstream header with browser meaning (`set-cookie`,
/// `clear-site-data`, `access-control-*`, `content-security-policy`,
/// `refresh`, `link`, `location`, origin-isolation headers, ...) would act on
/// the studio itself: only plain metadata the app or a person may read passes.
/// The plugin passed everything except the hop-by-hop headers.
const PASS_RESPONSE: [&str; 11] = [
    "cache-control",
    "etag",
    "last-modified",
    "expires",
    "date",
    "age",
    "vary",
    "retry-after",
    "request-id",
    "content-language",
    "content-range",
];

/// Prefixes of provider metadata headers that pass (`x-request-id`,
/// `x-ratelimit-*`, `x-fal-request-id`, `openai-processing-ms`, ...).
const PASS_RESPONSE_PREFIXES: [&str; 4] = ["x-", "openai-", "anthropic-", "ratelimit"];

/// `x-` headers that do have browser meaning.
const DROP_X_HEADERS: [&str; 8] = [
    "x-content-type-options",
    "x-frame-options",
    "x-xss-protection",
    "x-content-security-policy",
    "x-webkit-csp",
    "x-dns-prefetch-control",
    "x-permitted-cross-domain-policies",
    "x-download-options",
];

/// Whether an upstream response header is passed back to the app.
fn passes_response_header(name: &str) -> bool {
    if PASS_RESPONSE.contains(&name) {
        return true;
    }
    PASS_RESPONSE_PREFIXES.iter().any(|prefix| name.starts_with(prefix)) && !DROP_X_HEADERS.contains(&name)
}

/// The content type the app gets: the types an image API answers with pass,
/// anything else (HTML, XML, scripts, ...) becomes plain text so it can never
/// render as a page of the studio.
fn safe_content_type(value: &HeaderValue) -> HeaderValue {
    let text = value.to_str().unwrap_or("").to_ascii_lowercase();
    let essence = text.split(';').next().unwrap_or("").trim();
    let passes = matches!(essence, "application/json" | "application/x-ndjson" | "text/event-stream" | "text/plain" | "application/octet-stream")
        || (essence.starts_with("application/") && essence.ends_with("+json"))
        || ["image/", "video/", "audio/"].iter().any(|prefix| essence.starts_with(prefix) && essence.len() > prefix.len());
    if passes {
        value.clone()
    } else {
        HeaderValue::from_static("text/plain; charset=utf-8")
    }
}

/// OpenAI-shaped error so the app shows the reason instead of "Failed to fetch".
fn fail(status: u16, message: String, extra: Map<String, Value>) -> Response {
    let text = format!("gpt-image-playground proxy: {message}");
    if status >= 500 {
        tracing::warn!("{text}");
    } else {
        tracing::info!("{text}");
    }
    let mut error = Map::new();
    error.insert("message".into(), Value::String(message));
    error.insert("type".into(), json!("proxy_error"));
    error.extend(extra);
    json(status, json!({ "error": Value::Object(error) }))
}

pub async fn handle(state: &AppState, request: Request<Body>) -> Response {
    let settings = state.settings.get().await;
    let target = settings.proxy_target.clone();
    if target.is_empty() {
        let mut extra = Map::new();
        extra.insert("hint".into(), json!("dsh-gpt-image-playground/settings"));
        return fail(
            400,
            // The plugin named its DSH-era menu item ("Codex CLI & API proxy…"); the
            // desktop app calls it "Settings…" and the panel's tab "API proxy".
            "No proxy target set: open your avatar menu (top right) → Settings… → API proxy and enter the real API address (e.g. https://api.openai.com/v1)".into(),
            extra,
        );
    }
    let (parts, body) = request.into_parts();
    let raw_path = parts.uri.path();
    let pathname = js::decode_uri_component(raw_path).unwrap_or_else(|_| raw_path.to_string());
    let suffix = pathname.get(routes::PROXY.len()..).unwrap_or("").trim_start_matches('/');
    let upstream_text = format!("{}/{suffix}", target.trim_end_matches('/'));
    let mut upstream = match reqwest::Url::parse(&upstream_text) {
        Ok(url) => url,
        Err(_) => return fail(500, format!("Proxy target is not a valid address: {target}"), Map::new()),
    };
    upstream.set_query(parts.uri.query().filter(|q| !q.is_empty()));

    let method = match reqwest::Method::from_bytes(parts.method.as_str().as_bytes()) {
        Ok(method) => method,
        Err(_) => return fail(400, format!("Proxy failed: unsupported method {}", parts.method), Map::new()),
    };
    // Redirects are followed only within the target's own host (`outbound::api_client`).
    let mut builder = state.api_http.request(method, upstream.clone()).timeout(PROXY_TIMEOUT);
    for (name, value) in &parts.headers {
        let key = name.as_str();
        if SKIP_REQUEST.contains(&key) {
            continue;
        }
        if name == header::COOKIE {
            // Never hand the session secret to a third party.
            if let Some(cookie) = strip_session_cookie(value) {
                builder = builder.header(name.clone(), cookie);
            }
            continue;
        }
        builder = builder.header(name.clone(), value.clone());
    }
    let upstream_extra = || {
        let mut extra = Map::new();
        extra.insert("upstream".into(), Value::String(upstream.to_string()));
        extra
    };
    let has_body = parts.method != Method::GET && parts.method != Method::HEAD;
    if has_body {
        let declared = parts.headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
        let chunked = parts.headers.contains_key(header::TRANSFER_ENCODING);
        match declared {
            // The plugin read at most MAX_BODY_BYTES before giving up; a declared
            // larger body can be refused before anything is sent.
            Some(length) if length > MAX_BODY_BYTES as u64 => {
                return fail(502, format!("Proxy failed: {BODY_TOO_LARGE}"), upstream_extra());
            }
            // No length and not chunked: HTTP/1.1 says there is no body. Send an
            // empty one (`content-length: 0`) like the plugin's buffered fetch,
            // not an empty chunked stream.
            None if !chunked => builder = builder.header(header::CONTENT_LENGTH, 0).body(Vec::<u8>::new()),
            declared => {
                // Keep the client's length so the upstream sees a normal (not chunked) upload.
                if let Some(length) = declared {
                    builder = builder.header(header::CONTENT_LENGTH, length);
                }
                let stream = crate::http_util::limited_stream(body, MAX_BODY_BYTES, BODY_TOO_LARGE);
                builder = builder.body(reqwest::Body::wrap_stream(stream));
            }
        }
    }

    let response = match builder.send().await {
        Ok(response) => response,
        Err(error) => {
            let message = if error.is_timeout() {
                "Proxy request was cancelled or timed out".to_string()
            } else if let Some(own) = studio_error_in(&error) {
                // Our own body check stopped the upload: say why, as the plugin did.
                own.message.clone()
            } else {
                reqwest_message(&error)
            };
            return fail(502, format!("Proxy failed: {message}"), upstream_extra());
        }
    };

    let status = response.status().as_u16();
    if response.status().is_redirection() {
        // A redirect within the target was followed already; this one leads
        // elsewhere. The plugin followed it, which let the API point the
        // server at any address, this computer's network included.
        if let Some(location) = response.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty()) {
            let away = upstream.join(location).map(|url| crate::outbound::origin_of(&url)).unwrap_or_else(|_| location.chars().take(200).collect());
            return fail(
                502,
                format!("Proxy failed: the API redirected to {away}, a different address; the proxy only follows redirects within the proxy target"),
                upstream_extra(),
            );
        }
    }
    // Known only when reqwest did not decompress the body; then the client
    // gets the same `content-length` the plugin computed from its buffer.
    let length = response.content_length();
    let mut headers = Vec::new();
    for (name, value) in response.headers() {
        if name == header::CONTENT_TYPE {
            headers.push((name.clone(), safe_content_type(value)));
        } else if passes_response_header(name.as_str()) {
            headers.push((name.clone(), value.clone()));
        }
    }
    let stream = response.bytes_stream().map(|chunk| chunk.map_err(|error| std::io::Error::other(reqwest_message(&error))));
    let mut out = Response::new(Body::from_stream(stream));
    *out.status_mut() = axum::http::StatusCode::from_u16(status).unwrap_or(axum::http::StatusCode::BAD_GATEWAY);
    for (name, value) in headers {
        out.headers_mut().append::<HeaderName>(name, value);
    }
    // Whatever the body is, it is data for the app, never a document or a
    // script on the studio origin (a top-level visit gets a sandboxed,
    // script-less page with an opaque origin).
    out.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    out.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox"));
    // 1xx, 204 and 304 answers must not carry a length (RFC 9110 §8.6).
    let bodiless = status < 200 || status == 204 || status == 304;
    if let (Some(length), false) = (length, bodiless) {
        out.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    }
    out
}

/// Message of the proxy's own body-limit error.
const BODY_TOO_LARGE: &str = "request body too large";

/// The [`StudioError`] our request-body stream failed with, if that is what stopped the send.
fn studio_error_in(error: &reqwest::Error) -> Option<&StudioError> {
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(own) = cause.downcast_ref::<StudioError>() {
            return Some(own);
        }
        source = cause.source();
    }
    None
}

/// The `Cookie` header without `studio_session` (`None` when nothing else is left).
fn strip_session_cookie(value: &HeaderValue) -> Option<HeaderValue> {
    let text = value.to_str().ok()?;
    let kept: Vec<&str> = text
        .split(';')
        .map(str::trim)
        .filter(|pair| !pair.is_empty() && pair.split_once('=').map(|(name, _)| name.trim()) != Some(SESSION_COOKIE))
        .collect();
    if kept.is_empty() {
        return None;
    }
    HeaderValue::from_str(&kept.join("; ")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_headers_are_filtered() {
        for name in ["x-request-id", "x-ratelimit-remaining-requests", "openai-processing-ms", "request-id", "retry-after", "ratelimit-reset", "x-fal-request-id"] {
            assert!(passes_response_header(name), "{name}");
        }
        for name in [
            "set-cookie",
            "clear-site-data",
            "access-control-allow-origin",
            "content-security-policy",
            "content-security-policy-report-only",
            "location",
            "refresh",
            "link",
            "service-worker-allowed",
            "cross-origin-opener-policy",
            "cross-origin-embedder-policy",
            "cross-origin-resource-policy",
            "origin-agent-cluster",
            "permissions-policy",
            "www-authenticate",
            "content-disposition",
            "x-frame-options",
            "x-content-type-options",
            "content-encoding",
            "content-length",
            "transfer-encoding",
            "connection",
        ] {
            assert!(!passes_response_header(name), "{name}");
        }
        let kind = |text: &'static str| safe_content_type(&HeaderValue::from_static(text));
        for text in ["application/json; charset=utf-8", "image/png", "image/webp", "text/event-stream", "application/problem+json", "text/plain", "application/octet-stream"] {
            assert_eq!(kind(text), text);
        }
        for text in ["text/html", "TEXT/HTML; charset=utf-8", "application/xhtml+xml", "text/xml", "application/javascript", "image/", "multipart/x-mixed-replace"] {
            assert_eq!(kind(text), "text/plain; charset=utf-8", "{text}");
        }
    }

    #[test]
    fn session_cookie_is_removed() {
        let value = HeaderValue::from_static("a=1; studio_session=x; b=2");
        assert_eq!(strip_session_cookie(&value).unwrap(), "a=1; b=2");
        assert!(strip_session_cookie(&HeaderValue::from_static("studio_session=x")).is_none());
    }
}
