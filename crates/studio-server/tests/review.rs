//! Edge cases found in review: security bypass attempts, proxy body handling,
//! streamed chat events, cancellation on disconnect, and malformed input that
//! must answer with an error instead of a panic.

mod common;

use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::Router;
use common::*;
use futures::StreamExt;
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use studio_core::llm::{ChatRequest, Finish, Llm, LlmEvent, LlmStream, ModelRoute};
use studio_core::{CancellationToken, StudioResult};

/// Send raw HTTP/1.1 text and return the whole response as text.
async fn raw(addr: std::net::SocketAddr, request: &[u8]) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    stream.write_all(request).await.expect("write");
    let mut buffer = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut buffer)).await;
    String::from_utf8_lossy(&buffer).into_owned()
}

fn status_of(response: &str) -> u16 {
    response.split_whitespace().nth(1).and_then(|code| code.parse().ok()).unwrap_or(0)
}

/// Poll `flag` for up to five seconds.
async fn becomes_true(flag: &AtomicBool) -> bool {
    for _ in 0..250 {
        if flag.load(Ordering::SeqCst) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

// --- security ---------------------------------------------------------------

#[tokio::test]
async fn a_second_host_header_is_refused() {
    let test = TestServer::start(false).await;
    let port = test.addr().port();
    let request = format!("GET {BASE}/api/me HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nHost: evil.test\r\nConnection: close\r\n\r\n");
    let response = raw(test.addr(), request.as_bytes()).await;
    // hyper may refuse the request itself (400); it must never reach the route.
    assert!(matches!(status_of(&response), 400 | 403), "{response}");
}

#[tokio::test]
async fn static_exemptions_do_not_reach_the_api() {
    let test = TestServer::start(true).await;
    let port = test.addr().port();
    for path in [
        format!("{BASE}/app/../api/profiles"),
        format!("{BASE}/app/%2e%2e/api/profiles"),
        format!("{BASE}/app/..%2Fapi%2Fprofiles"),
        format!("{BASE}/app/..%5Capi%5Cprofiles"),
        "/shell/../plugins/dsh-gpt-image-playground/api/profiles".to_string(),
        "/shell/%2e%2e/plugins/dsh-gpt-image-playground/api/profiles".to_string(),
        "/shell/..%5C..%5CCargo.toml".to_string(),
        format!("/shell%2F..{BASE}/api/profiles"),
    ] {
        let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        let response = raw(test.addr(), request.as_bytes()).await;
        let status = status_of(&response);
        assert!(matches!(status, 401 | 404), "{path}: {response}");
        assert!(!response.contains("default-openai"), "{path} leaked the API: {response}");
    }
}

#[tokio::test]
async fn shell_prefix_is_removed_once() {
    // The shell's own file names may change; take any stylesheet it has.
    let shell = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shell");
    let css = std::fs::read_dir(shell)
        .expect("shell folder")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .find(|name| name.ends_with(".css"))
        .expect("a stylesheet in shell/");
    let test = TestServer::start(true).await;
    let ok = test.client.get(test.url(&format!("/shell/{css}"))).send().await.unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    assert_eq!(ok.headers()["content-type"], "text/css; charset=utf-8");
    let doubled = test.client.get(test.url(&format!("/shell/shell/{css}"))).send().await.unwrap();
    assert_eq!(doubled.status(), StatusCode::NOT_FOUND);
    let root = test.client.get(test.url("/")).send().await.unwrap();
    assert_eq!(root.status(), StatusCode::OK);
    assert_eq!(root.headers()["content-type"], "text/html; charset=utf-8");
}

// --- proxy --------------------------------------------------------------------

/// Upstream that reports what framing it received and answers with a fixed-length body.
async fn framing(request: Request) -> impl IntoResponse {
    let (parts, body) = request.into_parts();
    let header = |headers: &HeaderMap, name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    let mut received = 0usize;
    let mut stream = body.into_data_stream();
    while let Some(Ok(chunk)) = stream.next().await {
        received += chunk.len();
    }
    let reply = json!({
        "contentLength": header(&parts.headers, "content-length"),
        "transferEncoding": header(&parts.headers, "transfer-encoding"),
        "received": received,
    })
    .to_string();
    ([("content-type", "application/json")], reply)
}

async fn proxy_test() -> TestServer {
    let upstream = serve(Router::new().fallback(framing)).await;
    let test = TestServer::start(true).await;
    let (status, _) = test.post_json(&format!("{BASE}/settings"), json!({ "proxyTarget": format!("{upstream}/v1") })).await;
    assert_eq!(status, 200);
    test
}

#[tokio::test]
async fn proxy_sends_an_empty_body_without_chunking_and_keeps_the_length() {
    let test = proxy_test().await;
    for method in [Method::POST, Method::DELETE] {
        let response = test.request(method.clone(), &format!("{BASE}/proxy/things")).send().await.unwrap();
        assert_eq!(response.status(), 200);
        let length = response.headers().get("content-length").map(|v| v.to_str().unwrap().to_string());
        let text = response.text().await.unwrap();
        assert_eq!(length, Some(text.len().to_string()), "the upstream's length reaches the app");
        let seen: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(seen["transferEncoding"], Value::Null, "{method}: {seen}");
        assert_eq!(seen["contentLength"], "0", "{method}: {seen}");
    }
}

#[tokio::test]
async fn proxy_refuses_a_declared_body_over_the_limit() {
    let test = proxy_test().await;
    let port = test.addr().port();
    let cookie = test.cookie.clone().unwrap();
    let request = format!(
        "POST {BASE}/proxy/upload HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\nabc",
        200 * 1024 * 1024
    );
    let response = tokio::time::timeout(Duration::from_secs(5), raw(test.addr(), request.as_bytes())).await.expect("answered without waiting for 200 MB");
    assert_eq!(status_of(&response), 502, "{response}");
    assert!(response.contains(r#""message":"Proxy failed: request body too large""#), "{response}");
}

#[tokio::test]
async fn proxy_stops_a_chunked_body_over_the_limit() {
    let test = proxy_test().await;
    let chunk = bytes::Bytes::from(vec![b'x'; 1024 * 1024]);
    let stream = futures::stream::iter((0..97).map(move |_| Ok::<_, std::io::Error>(chunk.clone())));
    let (status, body) = send_json(
        test.request(Method::POST, &format!("{BASE}/proxy/upload")).header("content-type", "application/octet-stream").body(reqwest::Body::wrap_stream(stream)),
    )
    .await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["error"]["message"], "Proxy failed: request body too large", "{body}");
}

// --- text model bridge --------------------------------------------------------

/// A text model that streams "Hel" + "lo", or (with `hang`) one delta and then
/// waits until it is cancelled.
struct ScriptedLlm {
    hang: bool,
    cancelled: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl Llm for ScriptedLlm {
    async fn route(&self) -> Option<ModelRoute> {
        Some(ModelRoute { provider: "fake".into(), model: "fake-model".into() })
    }

    async fn stream(&self, _request: ChatRequest, cancel: CancellationToken) -> StudioResult<LlmStream> {
        if !self.hang {
            let events = vec![LlmEvent::TextDelta("Hel".into()), LlmEvent::TextDelta("lo".into()), LlmEvent::Finish(Finish::Stop)];
            return Ok(futures::stream::iter(events).boxed());
        }
        // The call counts as stopped when its token is cancelled or its stream
        // is dropped (either one ends the provider request in the real client).
        let watcher = self.cancelled.clone();
        tokio::spawn(async move {
            cancel.cancelled().await;
            watcher.store(true, Ordering::SeqCst);
        });
        let on_drop = SetOnDrop(self.cancelled.clone());
        let stream = futures::stream::once(async { LlmEvent::TextDelta("partial".into()) }).chain(futures::stream::once(async move {
            let _on_drop = on_drop;
            futures::future::pending::<LlmEvent>().await
        }));
        Ok(stream.boxed())
    }
}

/// Sets the flag when dropped.
struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

async fn configured(hang: bool) -> (TestServer, Arc<AtomicBool>, String) {
    let cancelled = Arc::new(AtomicBool::new(false));
    let test = TestServer::start_with_llm(true, Arc::new(ScriptedLlm { hang, cancelled: cancelled.clone() })).await;
    let (status, _) = test.post_json(&format!("{BASE}/settings/llm"), json!({ "baseUrl": "https://llm.invalid/v1", "model": "fake-model" })).await;
    assert_eq!(status, 200);
    let (_, agent) = test.get_json(&format!("{BASE}/settings/agent")).await;
    assert_eq!(agent["available"], true);
    let token = agent["token"].as_str().unwrap().to_string();
    (test, cancelled, token)
}

#[tokio::test]
async fn chat_stream_sends_deltas_then_completed() {
    let (test, _, token) = configured(false).await;
    let response = test
        .request(Method::POST, &format!("{BASE}/dsh-llm/v1/responses"))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(json!({ "model": "fake-model", "input": "hi", "stream": true }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "text/event-stream; charset=utf-8");
    assert_eq!(response.headers()["cache-control"], "no-store");
    let text = response.text().await.unwrap();
    let events: Vec<(&str, Value)> = text
        .split_terminator("\n\n")
        .map(|block| {
            let (head, data) = block.split_once('\n').expect("two lines");
            let kind = head.strip_prefix("event: ").expect("event line");
            let data: Value = serde_json::from_str(data.strip_prefix("data: ").expect("data line")).expect("json");
            assert_eq!(data["type"], kind, "{block}");
            (kind, data)
        })
        .collect();
    let kinds: Vec<&str> = events.iter().map(|(kind, _)| *kind).collect();
    assert_eq!(kinds, ["response.created", "response.output_text.delta", "response.output_text.delta", "response.completed"], "{text}");
    assert_eq!(events[0].1, json!({ "type": "response.created", "response": { "id": "resp_pending", "object": "response", "status": "in_progress", "output": [] } }));
    assert_eq!((events[1].1["delta"].clone(), events[2].1["delta"].clone()), (json!("Hel"), json!("lo")));
    assert!(text.ends_with("\n\n"));

    // The same request without `stream` answers with plain JSON.
    let (status, body) = send_json(
        test.request(Method::POST, &format!("{BASE}/dsh-llm/v1/responses"))
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(json!({ "model": "fake-model", "input": "hi" }).to_string()),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["object"], "response");
}

#[tokio::test]
async fn closing_a_chat_stream_cancels_the_model_call() {
    let (test, cancelled, token) = configured(true).await;
    let response = test
        .request(Method::POST, &format!("{BASE}/dsh-llm/v1/responses"))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(json!({ "model": "fake-model", "input": "hi", "stream": true }).to_string())
        .send()
        .await
        .unwrap();
    let mut chunks = response.bytes_stream();
    let mut seen = String::new();
    while !seen.contains("response.output_text.delta") {
        let chunk = tokio::time::timeout(Duration::from_secs(5), chunks.next()).await.expect("a delta").expect("open").unwrap();
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
    assert!(!cancelled.load(Ordering::SeqCst));
    drop(chunks);
    assert!(becomes_true(&cancelled).await, "the model call kept running after the client left");
}

#[tokio::test]
async fn leaving_an_assist_request_cancels_the_model_call() {
    let (test, cancelled, _) = configured(true).await;
    let quick = reqwest::Client::builder().timeout(Duration::from_millis(400)).build().unwrap();
    let outcome = quick
        .post(test.url(&format!("{BASE}/api/assist")))
        .header("cookie", test.cookie.clone().unwrap())
        .header("content-type", "application/json")
        .body(json!({ "action": "enhance", "prompt": "a fox" }).to_string())
        .send()
        .await;
    assert!(outcome.is_err(), "the fake model never answers, so the client gives up");
    assert!(becomes_true(&cancelled).await, "the model call kept running after the client left");
}

// --- malformed input ----------------------------------------------------------

#[tokio::test]
async fn codex_bridge_answers_malformed_bodies_with_400() {
    let test = TestServer::start(true).await;
    let (_, agent) = test.get_json(&format!("{BASE}/settings/agent")).await;
    let token = agent["token"].as_str().unwrap().to_string();
    let post = |content_type: &'static str, body: &'static str| {
        send_json(
            test.request(Method::POST, &format!("{BASE}/codex/v1/images/edits"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", content_type)
                .body(body),
        )
    };
    let cases: [(&str, &str, &str); 6] = [
        ("multipart/form-data", "--x\r\n\r\n", "Codex bridge: cannot read request ("),
        ("multipart/form-data; boundary=XX", "--XX\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nunterminated", "Codex bridge: cannot read request ("),
        ("multipart/form-data; boundary=XX", "garbage without parts", "Codex bridge: cannot read request ("),
        ("application/json", "{\"prompt\": ", "Codex bridge: cannot read request ("),
        ("application/json", "{\"prompt\":\"x\",\"images\":[\"data:image/png;base64\"]}", "Codex bridge: cannot read request (reference image must be a data URL)"),
        ("application/json", "null", "Prompt cannot be empty"),
    ];
    for (content_type, body, message) in cases {
        let (status, reply) = post(content_type, body).await;
        assert_eq!(status, 400, "{content_type} {body}: {reply}");
        assert_eq!(reply["error"]["type"], "codex_bridge_error");
        let text = reply["error"]["message"].as_str().unwrap();
        assert!(text.starts_with(message), "{content_type} {body}: {text}");
    }
    // A part with no name and a prompt that is a file are ignored, not fatal.
    let body = "--XX\r\nContent-Disposition: form-data\r\n\r\nnameless\r\n--XX\r\nContent-Disposition: form-data; name=\"prompt\"; filename=\"p.txt\"\r\n\r\nfile prompt\r\n--XX--\r\n";
    let (status, reply) = post("multipart/form-data; boundary=XX", body).await;
    assert_eq!((status, reply["error"]["message"].clone()), (400, json!("Prompt cannot be empty")));
}

#[tokio::test]
async fn malformed_paths_and_bodies_get_errors_not_panics() {
    let test = TestServer::start(true).await;
    let api = format!("{BASE}/api");
    assert_eq!(test.delete_json(&format!("{api}/profiles/%E0%A4%A")).await, (500, json!({ "error": "URI malformed" })));
    assert_eq!(test.delete_json(&format!("{api}/history/%ZZ")).await, (500, json!({ "error": "URI malformed" })));
    assert_eq!(test.get_json(&format!("{api}/backups/%ZZ")).await, (500, json!({ "error": "URI malformed" })));
    assert_eq!(test.get_json(&format!("{api}/backups/..%2Fsettings.json")).await, (404, json!({ "error": "backup not found" })));
    let malformed_app = test.client.get(test.url(&format!("{BASE}/app/%E0%A4%A"))).send().await.unwrap();
    assert_eq!(malformed_app.status(), StatusCode::NOT_FOUND);
    let malformed_proxy = test.request(Method::GET, &format!("{BASE}/proxy/%E0%A4%A")).send().await.unwrap();
    assert_eq!(malformed_proxy.status(), StatusCode::BAD_REQUEST, "no proxy target yet");
    let unset: Value = malformed_proxy.json().await.unwrap();
    let message = unset["error"]["message"].as_str().unwrap();
    assert!(message.contains("→ Settings… → API proxy") && !message.contains("Codex CLI & API proxy"), "names the desktop menu: {message}");

    // Settings: wrong JSON types are refused or ignored, never fatal.
    for body in [json!(null), json!(5), json!([1, 2]), json!({ "codexBin": 5 }), json!({ "backupKeep": "lots" }), json!({ "backupKeep": 1.5 })] {
        let (status, reply) = test.post_json(&format!("{BASE}/settings"), body.clone()).await;
        assert!(matches!(status, 200 | 400), "{body}: {status} {reply}");
    }
    for body in [json!({ "headers": [1] }), json!({ "reasoningEfforts": "high" }), json!({ "model": 5 }), json!({ "headers": { "bad name": "x" } })] {
        let (status, reply) = test.post_json(&format!("{BASE}/settings/llm"), body.clone()).await;
        assert_eq!(status, 400, "{body}: {reply}");
    }
    let (status, _) = send_json(test.request(Method::POST, &format!("{BASE}/settings/llm")).header("content-type", "application/json").body("{")).await;
    assert_eq!(status, 500);

    // /api/generate with every field of the wrong type still records a task.
    let upstream = serve(Router::new().fallback(|| async {
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, PNG);
        axum::Json(json!({ "data": [{ "b64_json": b64, "revised_prompt": 7 }] }))
    }))
    .await;
    let (status, _) = test.post_json(&format!("{api}/profiles"), json!({ "id": "p", "name": "P", "baseUrl": format!("{upstream}/v1"), "model": "m", "apiKey": "sk-123456789" })).await;
    assert_eq!(status, 200);
    let weird = json!({
        "prompt": "x", "profileId": "p", "n": { "a": 1 }, "size": 5, "quality": 5, "model": 3,
        "background": [], "format": null, "references": "not a list",
    });
    let (status, reply) = test.post_json(&format!("{api}/generate"), weird).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["task"]["params"], json!({ "size": "auto", "quality": "high", "n": 1, "background": [], "format": "png", "references": 0 }));
    assert_eq!(reply["task"]["revisedPrompt"], 7);
    let (status, reply) = test.post_json(&format!("{api}/generate"), json!({ "prompt": "x", "profileId": "p", "references": ["data:not;a;mime;base64,AAAA", 5] })).await;
    assert_eq!(status, 502, "{reply}");
    assert_eq!(reply["error"], "reference image must be a data URL");
    let (status, reply) = test.post_json(&format!("{api}/generate"), json!({ "prompt": "x", "profileId": "p", "references": ["data:bogus mime;base64,iVBORw0KGgo="] })).await;
    assert_eq!(status, 200, "a MIME type that does not parse is sent as plain bytes: {reply}");

    // Query values that are not numbers fall back like `Number(x) || n`.
    assert_eq!(test.get_json(&format!("{api}/history?limit=abc")).await.0, 200);
    assert_eq!(test.get_json(&format!("{api}/history?limit=-5")).await.0, 200);
    assert_eq!(test.get_json(&format!("{api}/inbox?since=%ZZ")).await.0, 200);
}
