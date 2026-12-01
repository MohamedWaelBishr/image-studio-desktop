//! Response and request helpers shared by the routes (ports of `json`,
//! `readBody` and `readRawBody` in `lib/index.js`).

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::{Bytes, BytesMut};
use futures::{Stream, StreamExt};
use serde_json::Value;
use studio_core::{CancellationToken, StudioError};
use tokio_util::sync::DropGuard;

/// Default request body limit (`MAX_BODY_BYTES`, index.js:52).
pub const MAX_BODY_BYTES: usize = 96 * 1024 * 1024;

/// `json(res, status, body)`: JSON with `no-store` caching.
pub fn json(status: u16, body: Value) -> Response {
    let payload = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8")),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        payload,
    )
        .into_response()
}

/// `{ error: message }` with `status`.
pub fn error(status: u16, message: impl Into<String>) -> Response {
    json(status, serde_json::json!({ "error": message.into() }))
}

/// The request's `content-type` header as text (empty when missing).
pub fn content_type(headers: &HeaderMap) -> String {
    headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
}

/// `/^<prefix>\b/i.test(contentType)`: `prefix` at the start, followed by a non-word char or the end.
pub fn content_type_is(headers: &HeaderMap, prefix: &str) -> bool {
    let value = content_type(headers).to_ascii_lowercase();
    match value.strip_prefix(prefix) {
        Some(rest) => !matches!(rest.chars().next(), Some(c) if c.is_ascii_alphanumeric() || c == '_'),
        None => false,
    }
}

/// JSON-only check used by the state-changing routes.
pub fn is_json(headers: &HeaderMap) -> bool {
    content_type_is(headers, "application/json")
}

/// The body's chunks, failing once more than `limit` bytes have arrived.
pub fn limited_stream(body: Body, limit: usize, message: &'static str) -> impl Stream<Item = Result<Bytes, StudioError>> + Send + Unpin {
    let mut total = 0usize;
    body.into_data_stream().map(move |chunk| {
        let chunk = chunk.map_err(|error| StudioError::new(error.to_string()))?;
        total = total.saturating_add(chunk.len());
        if total > limit {
            return Err(StudioError::status(413, message));
        }
        Ok(chunk)
    })
}

/// `readRawBody`: the whole body, refusing more than `limit` bytes
/// (the error says "request body too large").
pub async fn read_raw(body: Body, limit: usize) -> Result<Bytes, StudioError> {
    let mut stream = limited_stream(body, limit, "request body too large");
    let mut buffer = BytesMut::new();
    while let Some(chunk) = stream.next().await {
        buffer.extend_from_slice(&chunk?);
    }
    Ok(buffer.freeze())
}

/// `readBody`: `None` for an empty body, else parsed JSON ("request body must be JSON").
pub async fn read_json(body: Body) -> Result<Option<Value>, StudioError> {
    let raw = read_raw(body, MAX_BODY_BYTES).await?;
    if raw.is_empty() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&raw);
    serde_json::from_str(&text).map(Some).map_err(|_| StudioError::new("request body must be JSON"))
}

/// `readBody(req) ?? {}`.
pub async fn read_json_object(body: Body) -> Result<Value, StudioError> {
    Ok(read_json(body).await?.unwrap_or_else(|| Value::Object(Default::default())))
}

/// A token for one request's work. It is a child of the server's shutdown
/// token, and the returned guard cancels it when dropped: axum drops the
/// handler future when the client disconnects, which drops the guard.
pub fn request_token(shutdown: &CancellationToken) -> (CancellationToken, DropGuard) {
    let token = shutdown.child_token();
    let guard = token.clone().drop_guard();
    (token, guard)
}

/// A readable message for a `reqwest` error, including its causes
/// (reqwest's own text is only "error sending request for url (...)").
pub fn reqwest_message(error: &reqwest::Error) -> String {
    let mut message = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        let text = cause.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = cause.source();
    }
    message
}

/// Query parameter `name` (percent-decoded, `+` as space), like `URLSearchParams.get`.
pub fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    let query = query?;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (decode_form(key) == name).then(|| decode_form(value))
    })
}

fn decode_form(text: &str) -> String {
    let spaced = text.replace('+', " ");
    percent_encoding::percent_decode_str(&spaced).decode_utf8_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_type_word_boundary() {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("Application/JSON; charset=utf-8"));
        assert!(is_json(&headers));
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/jsonx"));
        assert!(!is_json(&headers));
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        assert!(!is_json(&headers));
    }

    #[test]
    fn query_params_decode() {
        assert_eq!(query_param(Some("a=1&name=x%20y+z"), "name").as_deref(), Some("x y z"));
        assert_eq!(query_param(Some("a=1"), "b"), None);
        assert_eq!(query_param(Some("flag"), "flag").as_deref(), Some(""));
    }
}
