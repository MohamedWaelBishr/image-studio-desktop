//! Codex bridge token checks, the Agent chat bridge and the JSON-only guards
//! of the `/api` routes that run local tools. Subsystems that are not under
//! test here are never reached: every request stops at a check first.

mod common;

use common::*;
use futures::StreamExt;
use reqwest::Method;
use serde_json::{json, Value};
use std::sync::Arc;
use studio_core::llm::{ChatRequest, Llm, LlmStream, ModelRoute};
use studio_core::{CancellationToken, StudioError, StudioResult};

/// A text model that is always "down": every call fails before streaming.
struct DownLlm;

#[async_trait::async_trait]
impl Llm for DownLlm {
    async fn route(&self) -> Option<ModelRoute> {
        Some(ModelRoute { provider: "fake".into(), model: "fake-model".into() })
    }

    async fn stream(&self, _request: ChatRequest, _cancel: CancellationToken) -> StudioResult<LlmStream> {
        Err(StudioError::status(503, "fake model is down"))
    }
}

async fn token(test: &TestServer) -> String {
    let (status, agent) = test.get_json(&format!("{BASE}/settings/agent")).await;
    assert_eq!(status, 200);
    let token = agent["token"].as_str().unwrap().to_string();
    assert!(token.len() >= 32);
    token
}

#[tokio::test]
async fn codex_bridge_requires_the_token() {
    for require_session in [false, true] {
        let test = TestServer::start(require_session).await;
        let token = token(&test).await;
        let base = format!("{BASE}/codex/v1");

        let missing = test.request(Method::POST, &format!("{base}/images/generations")).header("content-type", "text/plain").body(r#"{"prompt":"x"}"#);
        let (status, body) = send_json(missing).await;
        assert_eq!(status, 401);
        assert_eq!(body["error"]["type"], "codex_bridge_error");
        let wrong = test.request(Method::POST, &format!("{base}/images/generations")).header("authorization", "Bearer nope").body("{}");
        assert_eq!(send_json(wrong).await.0, 401);
        let almost = test.request(Method::GET, &format!("{base}/models")).header("authorization", format!("Bearer {}x", &token[..token.len() - 1]));
        assert_eq!(send_json(almost).await.0, 401);

        let auth = format!("Bearer {token}");
        let (status, models) = send_json(test.request(Method::GET, &format!("{base}/models")).header("authorization", &auth)).await;
        assert_eq!(status, 200);
        assert_eq!(models, json!({ "object": "list", "data": [{ "id": "codex-image", "object": "model", "owned_by": "codex-cli" }] }));

        let empty = test.request(Method::POST, &format!("{base}/images/generations")).header("authorization", &auth).header("content-type", "application/json").body(r#"{"prompt":"  "}"#);
        assert_eq!(send_json(empty).await, (400, json!({ "error": { "message": "Prompt cannot be empty", "type": "codex_bridge_error" } })));
        let broken = test.request(Method::POST, &format!("{base}/images/edits")).header("authorization", &auth).header("content-type", "application/json").body("{");
        let (status, body) = send_json(broken).await;
        assert_eq!(status, 400);
        assert!(body["error"]["message"].as_str().unwrap().starts_with("Codex bridge: cannot read request ("));
        let unsupported = test.request(Method::GET, &format!("{base}/images/generations")).header("authorization", &auth);
        let (status, body) = send_json(unsupported).await;
        assert_eq!(status, 404);
        assert_eq!(body["error"]["message"], "Codex bridge: unsupported endpoint GET /v1/images/generations");
    }
}

#[tokio::test]
async fn chat_bridge_and_agent_info() {
    let test = TestServer::start_with_llm(false, Arc::new(DownLlm)).await;
    let token = token(&test).await;
    let auth = format!("Bearer {token}");
    let base = format!("{BASE}/dsh-llm/v1");

    // Not configured yet: the bridge says so, Agent info says unavailable.
    let (_, agent) = test.get_json(&format!("{BASE}/settings/agent")).await;
    assert_eq!(agent["available"], false);
    assert_eq!(agent["model"], Value::Null);
    assert_eq!(agent["chatRoute"], format!("{BASE}/dsh-llm/v1"));
    assert_eq!(agent["codexRoute"], format!("{BASE}/codex/v1"));
    let (status, body) = send_json(test.request(Method::GET, &format!("{base}/models")).header("authorization", &auth)).await;
    assert_eq!(status, 503);
    assert_eq!(body["error"]["message"], studio_core::llm::NOT_CONFIGURED);
    let (_, assist) = test.get_json(&format!("{BASE}/api/assist")).await;
    assert_eq!(assist, json!({ "available": false, "reason": studio_core::llm::NOT_CONFIGURED }));
    assert_eq!(test.post_json(&format!("{BASE}/api/assist"), json!({ "action": "enhance", "prompt": "x" })).await.0, 503);

    let (status, _) = test.post_json(&format!("{BASE}/settings/llm"), json!({ "baseUrl": "https://llm.invalid/v1", "model": "fake-model" })).await;
    assert_eq!(status, 200);

    let (_, agent) = test.get_json(&format!("{BASE}/settings/agent")).await;
    assert_eq!(agent["available"], true);
    assert_eq!(agent["model"], json!({ "provider": "fake", "model": "fake-model" }));
    let (_, assist) = test.get_json(&format!("{BASE}/api/assist")).await;
    assert_eq!(assist, json!({ "available": true, "model": "fake-model", "provider": "fake" }));

    let wrong = test.request(Method::GET, &format!("{base}/models")).header("authorization", "Bearer nope");
    let (status, body) = send_json(wrong).await;
    assert_eq!(status, 401);
    assert_eq!(body["error"]["type"], "dsh_llm_error");
    let (status, models) = send_json(test.request(Method::GET, &format!("{base}/models")).header("authorization", &auth)).await;
    assert_eq!(status, 200);
    assert_eq!(models, json!({ "object": "list", "data": [{ "id": "fake-model", "object": "model", "owned_by": "fake" }] }));

    let plain = test.request(Method::POST, &format!("{base}/responses")).header("authorization", &auth).header("content-type", "text/plain").body("{}");
    assert_eq!(send_json(plain).await.0, 415);
    let unsupported = test.request(Method::POST, &format!("{base}/chat/completions")).header("authorization", &auth).header("content-type", "application/json").body("{}");
    assert_eq!(send_json(unsupported).await.0, 404);

    // Non-streamed failure: an OpenAI-shaped error.
    let request = json!({ "model": "fake-model", "input": "hi" });
    let call = test.request(Method::POST, &format!("{base}/responses")).header("authorization", &auth).header("content-type", "application/json").body(request.to_string());
    let (status, body) = send_json(call).await;
    assert!(status >= 400, "{status} {body}");
    assert_eq!(body["error"]["type"], "dsh_llm_error");

    // Streamed: server-sent events, `response.created` first, then the outcome.
    let streamed = json!({ "model": "fake-model", "input": "hi", "stream": true });
    let response = test
        .request(Method::POST, &format!("{base}/responses"))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(streamed.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "text/event-stream; charset=utf-8");
    assert_eq!(response.headers()["cache-control"], "no-store");
    let mut text = String::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        text.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
    }
    let events: Vec<&str> = text.split("\n\n").filter(|e| !e.is_empty()).collect();
    assert_eq!(
        events[0],
        r#"event: response.created
data: {"type":"response.created","response":{"id":"resp_pending","object":"response","status":"in_progress","output":[]}}"#
    );
    let last = events.last().unwrap();
    assert!(last.starts_with("event: response.failed\ndata: ") || last.starts_with("event: response.completed\ndata: "), "{text}");
    for event in &events {
        let (head, data) = event.split_once('\n').unwrap();
        let kind = head.strip_prefix("event: ").unwrap();
        let value: Value = serde_json::from_str(data.strip_prefix("data: ").unwrap()).unwrap();
        assert_eq!(value["type"], kind);
    }
}

#[tokio::test]
async fn local_tool_routes_refuse_simple_requests() {
    let test = TestServer::start(false).await;
    let post = |path: &str, kind: &str, body: &'static str| test.request(Method::POST, &format!("{BASE}/api{path}")).header("content-type", kind).body(body);

    assert_eq!(send_json(post("/assist", "text/plain", "{}")).await, (415, json!({ "error": "assist requests must be application/json" })));
    assert_eq!(send_json(post("/vision", "text/plain", "{}")).await, (415, json!({ "error": "vision requests must be application/json" })));
    assert_eq!(send_json(post("/import", "text/plain", "{}")).await, (415, json!({ "error": "import requests must be application/json" })));
    assert_eq!(send_json(post("/upscaler/install", "text/plain", "{}")).await, (415, json!({ "error": "install requests must be application/json" })));
    assert_eq!(
        send_json(post("/upscale", "text/plain", "x")).await,
        (415, json!({ "error": "send the image as image/png, image/jpeg or image/webp" }))
    );
    assert_eq!(send_json(post("/backups?name=x.zip", "text/plain", "x")).await, (415, json!({ "error": "backups must be posted as application/zip" })));

    // Slide checks validate before Codex runs.
    let vision_path = format!("{BASE}/api/vision");
    let vision = |body: Value| test.post_json(&vision_path, body);
    assert_eq!(vision(json!({ "kind": "style", "slides": [{ "image": "aGVsbG8gd29ybGQ=" }] })).await, (400, json!({ "error": "Send the reference slide and at least one other slide" })));
    assert_eq!(vision(json!({ "kind": "text", "slides": [] })).await, (400, json!({ "error": "Send at least one image" })));
    assert_eq!(vision(json!({ "kind": "verify", "slides": [{ "image": "" }] })).await, (400, json!({ "error": "Every slide needs its image" })));
}
