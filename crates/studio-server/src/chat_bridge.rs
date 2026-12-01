//! OpenAI Responses API look-alike on the configured text model, used by
//! Agent chat (port of index.js:845-905). Same token as the Codex bridge; JSON
//! bodies only, so a browser can only reach it after a CORS preflight.

use crate::codex_bridge::token_ok;
use crate::http_util::{is_json, json, read_json_object, request_token};
use crate::state::AppState;
use axum::body::Body;
use axum::http::{header, HeaderValue, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde_json::{json, Value};
use std::sync::Arc;
use studio_core::llm::{Llm, NOT_CONFIGURED};
use studio_core::{routes, CancellationToken};
use tokio::sync::mpsc;

fn fail(status: u16, message: impl Into<String>) -> Response {
    json(status, json!({ "error": { "message": message.into(), "type": "dsh_llm_error" } }))
}

/// One server-sent event: `event: <type>\ndata: <json>\n\n` (index.js:883).
pub fn sse_event(event: &Value) -> Bytes {
    let kind = event.get("type").and_then(Value::as_str).unwrap_or("message");
    Bytes::from(format!("event: {kind}\ndata: {event}\n\n"))
}

pub async fn handle(state: &AppState, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().get(routes::CHAT.len()..).unwrap_or("").trim_end_matches('/').to_string();
    match token_ok(state, request.headers()).await {
        Ok(true) => {}
        Ok(false) => return fail(401, "Text model bridge: missing or wrong API Key. Reopen Image Studio to refresh the Agent setup."),
        Err(e) => return fail(500, e.message),
    }
    if !state.settings.get().await.llm.is_configured() {
        return fail(503, NOT_CONFIGURED);
    }
    if method == Method::GET && path.ends_with("/models") {
        let data = match state.llm.route().await {
            Some(route) => json!([{ "id": route.model, "object": "model", "owned_by": route.provider }]),
            None => json!([]),
        };
        return json(200, json!({ "object": "list", "data": data }));
    }
    if method != Method::POST || !path.ends_with("/responses") {
        return fail(404, format!("Text model bridge: unsupported endpoint {method} {path}"));
    }
    if !is_json(request.headers()) {
        return fail(415, "Requests must be application/json");
    }
    let body = match read_json_object(request.into_body()).await {
        Ok(body) => body,
        Err(e) => return fail(400, format!("Text model bridge: cannot read request ({})", e.message)),
    };

    if body.get("stream") == Some(&Value::Bool(true)) {
        return stream_response(state, body);
    }
    let (cancel, _guard) = request_token(&state.shutdown);
    match studio_llm::responses::run_responses(state.llm.as_ref(), &body, cancel.clone(), None).await {
        Ok(response) => json(200, response),
        Err(e) => {
            if !cancel.is_cancelled() {
                tracing::warn!("gpt-image-playground: text model call failed: {}", e.message);
            }
            fail(bridge_status(e.status_or(502)), e.message)
        }
    }
}

/// Status for a text-model failure on this route. On the bridge, 401 means
/// "wrong bridge token" and makes the app rebuild its Agent setup, so a
/// provider's own 401/403 (a bad provider key) is answered as 502 with the
/// provider's message instead.
fn bridge_status(status: u16) -> u16 {
    if status == 401 || status == 403 { 502 } else { status }
}

/// `stream: true`: answer with server-sent events while the model runs.
fn stream_response(state: &AppState, body: Value) -> Response {
    let (cancel, guard) = request_token(&state.shutdown);
    let (out_tx, out_rx) = mpsc::unbounded_channel::<Bytes>();
    let _ = out_tx.send(sse_event(&json!({
        "type": "response.created",
        "response": { "id": "resp_pending", "object": "response", "status": "in_progress", "output": [] },
    })));
    tokio::spawn(run_stream(state.llm.clone(), body, cancel, out_tx));

    // The guard lives as long as the body: when the client goes away, hyper
    // drops the body, the guard cancels the token and the model call stops.
    let events = futures::stream::unfold((out_rx, guard), |(mut rx, guard)| async move {
        rx.recv().await.map(|chunk| (Ok::<Bytes, std::io::Error>(chunk), (rx, guard)))
    });
    let mut response = (StatusCode::OK, Body::from_stream(events)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream; charset=utf-8"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    response
}

async fn run_stream(llm: Arc<dyn Llm>, body: Value, cancel: CancellationToken, out: mpsc::UnboundedSender<Bytes>) {
    let send_delta = |delta: String| {
        let _ = out.send(sse_event(&json!({ "type": "response.output_text.delta", "delta": delta })));
    };
    let (delta_tx, mut delta_rx) = mpsc::unbounded_channel::<String>();
    let run = studio_llm::responses::run_responses(llm.as_ref(), &body, cancel.clone(), Some(delta_tx));
    tokio::pin!(run);
    let mut deltas_open = true;
    let result = loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            delta = delta_rx.recv(), if deltas_open => match delta {
                Some(delta) => send_delta(delta),
                None => deltas_open = false,
            },
            result = &mut run => break result,
        }
    };
    while let Ok(delta) = delta_rx.try_recv() {
        send_delta(delta);
    }
    if cancel.is_cancelled() {
        return;
    }
    match result {
        Ok(response) => {
            let _ = out.send(sse_event(&json!({ "type": "response.completed", "response": response })));
        }
        Err(e) => {
            tracing::warn!("gpt-image-playground: text model call failed: {}", e.message);
            let _ = out.send(sse_event(&json!({ "type": "response.failed", "error": { "message": e.message }, "message": e.message })));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_format() {
        let bytes = sse_event(&json!({ "type": "response.output_text.delta", "delta": "hi" }));
        assert_eq!(&bytes[..], b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n");
    }
}

#[cfg(test)]
mod bridge_status_tests {
    #[test]
    fn provider_auth_errors_do_not_look_like_a_bad_bridge_token() {
        assert_eq!(super::bridge_status(401), 502);
        assert_eq!(super::bridge_status(403), 502);
        assert_eq!(super::bridge_status(429), 429);
        assert_eq!(super::bridge_status(503), 503);
    }
}
