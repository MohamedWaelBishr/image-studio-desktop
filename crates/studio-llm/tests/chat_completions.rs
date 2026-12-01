//! End-to-end tests of the Chat Completions client against a fake
//! OpenAI-compatible server (axum) that streams server-sent events in
//! deliberately awkward chunks.

use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use futures::{stream, StreamExt};
use serde_json::{json, Map, Value};
use studio_core::llm::{
    ChatMessage, ChatRequest, Finish, Llm, LlmEvent, Reasoning, ToolCall, NOT_CONFIGURED,
};
use studio_core::{CancellationToken, LlmSettings, Settings, SettingsStore};
use studio_llm::{test_connection, OpenAiCompatLlm};

#[derive(Clone, Default)]
struct Captured {
    requests: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
    /// Set when the server drops a streamed body (the client went away).
    body_dropped: Arc<AtomicBool>,
}

/// Flags `Captured::body_dropped` when the server drops the response body.
struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl Captured {
    fn last(&self) -> (HeaderMap, Value) {
        self.requests
            .lock()
            .expect("lock")
            .last()
            .cloned()
            .expect("a request")
    }
}

/// One `data:` event.
fn event(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn delta(delta: Value) -> String {
    event(
        json!({ "id": "x", "object": "chat.completion.chunk", "choices": [{ "index": 0, "delta": delta, "finish_reason": null }] }),
    )
}

fn finish(reason: &str) -> String {
    event(json!({ "id": "x", "choices": [{ "index": 0, "delta": {}, "finish_reason": reason }] }))
}

/// Split `text` into chunks of `size` bytes (cutting through lines and even
/// UTF-8 characters) and stream them with a small pause between each.
fn chunked(text: String, size: usize) -> Body {
    let bytes = text.into_bytes();
    let chunks: Vec<Bytes> = bytes.chunks(size).map(Bytes::copy_from_slice).collect();
    let body = stream::iter(chunks).then(|chunk| async move {
        tokio::time::sleep(Duration::from_millis(2)).await;
        Ok::<_, Infallible>(chunk)
    });
    Body::from_stream(body)
}

fn sse(body: Body) -> Response {
    ([("content-type", "text/event-stream")], body).into_response()
}

async fn completions(
    State(captured): State<Captured>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    captured
        .requests
        .lock()
        .expect("lock")
        .push((headers, body.clone()));
    let model = body["model"].as_str().unwrap_or_default().to_string();
    let streaming = body["stream"].as_bool().unwrap_or(false);
    match model.as_str() {
        "text" => {
            let text = [
                ": keep-alive\n\n".to_string(),
                delta(json!({ "role": "assistant", "content": "" })),
                delta(json!({ "content": "Hello, " })),
                delta(json!({ "content": "wörld" })),
                finish("stop"),
                "data: [DONE]\n\n".to_string(),
            ]
            .concat();
            sse(chunked(text, 7))
        }
        "reasoning" => {
            let text = [
                delta(json!({ "reasoning_content": "Let me " })),
                // OpenRouter-style field name.
                delta(json!({ "reasoning": "think." })),
                delta(json!({ "content": "Done" })),
                finish("stop"),
                "data: [DONE]\r\n\r\n".to_string(),
            ]
            .concat();
            sse(chunked(text, 11))
        }
        "tools" => {
            let call = |index: u64, id: Option<&str>, name: Option<&str>, arguments: &str| {
                let mut function = Map::new();
                if let Some(name) = name {
                    function.insert("name".into(), name.into());
                }
                function.insert("arguments".into(), arguments.into());
                let mut call = json!({ "index": index, "function": function });
                if let Some(id) = id {
                    call["id"] = id.into();
                    call["type"] = "function".into();
                }
                delta(json!({ "tool_calls": [call] }))
            };
            let text = [
                delta(json!({ "content": "Making it." })),
                call(0, Some("call_a"), Some("generate_image"), ""),
                call(0, None, None, "{\"id\":\"co"),
                call(1, Some("call_b"), Some("note"), "{\"t"),
                call(0, None, None, "ver\",\"prompt\":\"a lighthouse\"}"),
                call(1, None, None, "ext\":\"hi\"}"),
                finish("tool_calls"),
                "data: [DONE]\n\n".to_string(),
            ]
            .concat();
            sse(chunked(text, 5))
        }
        "length" => {
            let text = [delta(json!({ "content": "Cut" })), finish("length"), "data: [DONE]\n\n".to_string()].concat();
            sse(chunked(text, 64))
        }
        "unauthorized" => {
            (StatusCode::UNAUTHORIZED, Json(json!({ "error": { "message": "Invalid API key", "type": "auth" } })))
                .into_response()
        }
        "teapot" => (StatusCode::IM_A_TEAPOT, "not json").into_response(),
        "stall" => {
            let first = stream::once(async { Ok::<_, Infallible>(Bytes::from(delta(json!({ "content": "Hel" })))) });
            sse(Body::from_stream(first.chain(stream::pending())))
        }
        "endless" => {
            // One delta, then a keep-alive comment every 20 ms until the client leaves.
            let flag = DropFlag(captured.body_dropped.clone());
            let first = delta(json!({ "content": "Hel" }));
            let body = stream::unfold((0u64, flag), move |(n, flag)| {
                let first = first.clone();
                async move {
                    if n > 0 {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    let text = if n == 0 { first } else { ": keep-alive\n\n".to_string() };
                    Some((Ok::<_, Infallible>(Bytes::from(text)), (n + 1, flag)))
                }
            });
            sse(Body::from_stream(body))
        }
        "truncated" => {
            // Closes the connection mid-answer: no finish_reason, no [DONE].
            ([("content-type", "text/event-stream"), ("connection", "close")], delta(json!({ "content": "Half" })))
                .into_response()
        }
        "html" => ([("content-type", "text/html")], "<html><body>Bad gateway</body></html>").into_response(),
        "midstream-error" => {
            let text = [delta(json!({ "content": "Hi" })), event(json!({ "error": { "message": "overloaded" } }))].concat();
            sse(chunked(text, 64))
        }
        "plain-json" | "ok" if !streaming || model == "plain-json" => Json(json!({
            "id": "c",
            "model": "ok-2024",
            "choices": [{ "index": 0, "finish_reason": "stop", "message": { "role": "assistant", "content": "OK" } }]
        }))
        .into_response(),
        _ => (StatusCode::BAD_REQUEST, Json(json!({ "error": "unknown model" }))).into_response(),
    }
}

/// Start the fake server; returns its base URL (without `/v1`) and the request log.
async fn fake_server() -> (String, Captured) {
    let captured = Captured::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(completions))
        .with_state(captured.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{address}"), captured)
}

fn llm_settings(base: &str, model: &str) -> LlmSettings {
    let mut headers = Map::new();
    headers.insert("X-Title".into(), "Image Studio".into());
    LlmSettings {
        preset: "deepseek".into(),
        provider: String::new(),
        base_url: base.into(),
        api_key: "sk-test".into(),
        model: model.into(),
        reasoning_efforts: vec!["low".into(), "high".into()],
        headers,
    }
}

fn client(base: &str, model: &str) -> OpenAiCompatLlm {
    let settings = Settings {
        llm: llm_settings(base, model),
        ..Settings::default()
    };
    let store = SettingsStore::with_settings(
        std::env::temp_dir().join("studio-llm-test-unused.json"),
        settings,
    );
    OpenAiCompatLlm::new(store, reqwest::Client::new())
}

async fn collect(llm: &OpenAiCompatLlm, request: ChatRequest) -> Vec<LlmEvent> {
    let stream = llm
        .stream(request, CancellationToken::new())
        .await
        .expect("stream starts");
    tokio::time::timeout(Duration::from_secs(10), stream.collect::<Vec<_>>())
        .await
        .expect("stream ends")
}

/// Merge consecutive text/reasoning deltas so assertions do not depend on chunking.
fn merged(events: Vec<LlmEvent>) -> Vec<LlmEvent> {
    let mut out: Vec<LlmEvent> = Vec::new();
    for event in events {
        match (out.last_mut(), event) {
            (Some(LlmEvent::TextDelta(text)), LlmEvent::TextDelta(more)) => text.push_str(&more),
            (Some(LlmEvent::ReasoningDelta(text)), LlmEvent::ReasoningDelta(more)) => {
                text.push_str(&more)
            }
            (_, event) => out.push(event),
        }
    }
    out
}

#[tokio::test]
async fn streams_text_and_sends_the_expected_request() {
    let (base, captured) = fake_server().await;
    let llm = client(&base, "text");
    let route = llm.route().await.expect("configured");
    assert_eq!(
        (route.provider.as_str(), route.model.as_str()),
        ("deepseek", "text")
    );

    let request = ChatRequest {
        system: Some("Be nice.".into()),
        messages: vec![ChatMessage::user_text("hi")],
        max_tokens: Some(321),
        reasoning: Reasoning::Most,
        tools: vec![],
    };
    let events = merged(collect(&llm, request).await);
    assert_eq!(
        events,
        vec![
            LlmEvent::TextDelta("Hello, wörld".into()),
            LlmEvent::Finish(Finish::Stop)
        ]
    );

    let (headers, body) = captured.last();
    assert_eq!(
        headers.get("authorization").and_then(|v| v.to_str().ok()),
        Some("Bearer sk-test")
    );
    assert_eq!(
        headers.get("x-title").and_then(|v| v.to_str().ok()),
        Some("Image Studio")
    );
    assert_eq!(body["stream"], true);
    assert_eq!(body["max_tokens"], 321);
    assert_eq!(body["reasoning_effort"], "high");
    assert_eq!(
        body["messages"],
        json!([{ "role": "system", "content": "Be nice." }, { "role": "user", "content": "hi" }])
    );
    assert!(body.get("tools").is_none());
}

#[tokio::test]
async fn streams_reasoning_from_either_field() {
    let (base, _) = fake_server().await;
    let events = merged(
        collect(
            &client(&base, "reasoning"),
            ChatRequest {
                messages: vec![ChatMessage::user_text("q")],
                ..Default::default()
            },
        )
        .await,
    );
    assert_eq!(
        events,
        vec![
            LlmEvent::ReasoningDelta("Let me think.".into()),
            LlmEvent::TextDelta("Done".into()),
            LlmEvent::Finish(Finish::Stop),
        ]
    );
}

#[tokio::test]
async fn assembles_tool_calls_split_across_chunks() {
    let (base, captured) = fake_server().await;
    let request = ChatRequest {
        messages: vec![
            ChatMessage::user_text("draw"),
            ChatMessage::Assistant {
                text: String::new(),
                reasoning: Some("earlier thought".into()),
                tool_calls: vec![ToolCall {
                    id: "call_0".into(),
                    name: "note".into(),
                    arguments: "{}".into(),
                }],
            },
            ChatMessage::Tool {
                call_id: "call_0".into(),
                content: "ok".into(),
            },
        ],
        tools: vec![studio_core::llm::ToolSpec {
            name: "generate_image".into(),
            description: "make one image".into(),
            parameters: json!({ "type": "object", "properties": {} }),
        }],
        ..Default::default()
    };
    let events = merged(collect(&client(&base, "tools"), request).await);
    assert_eq!(
        events,
        vec![
            LlmEvent::TextDelta("Making it.".into()),
            LlmEvent::ToolCall(ToolCall {
                id: "call_a".into(),
                name: "generate_image".into(),
                arguments: "{\"id\":\"cover\",\"prompt\":\"a lighthouse\"}".into(),
            }),
            LlmEvent::ToolCall(ToolCall {
                id: "call_b".into(),
                name: "note".into(),
                arguments: "{\"text\":\"hi\"}".into()
            }),
            LlmEvent::Finish(Finish::ToolCalls),
        ]
    );

    // DeepSeek needs the earlier reasoning back in tool conversations.
    let (_, body) = captured.last();
    assert_eq!(body["messages"][1]["reasoning_content"], "earlier thought");
    assert_eq!(body["messages"][1]["tool_calls"][0]["id"], "call_0");
    assert_eq!(
        body["messages"][2],
        json!({ "role": "tool", "tool_call_id": "call_0", "content": "ok" })
    );
    assert_eq!(body["tools"][0]["function"]["name"], "generate_image");
}

#[tokio::test]
async fn length_finish_is_max_tokens() {
    let (base, _) = fake_server().await;
    let events = merged(
        collect(
            &client(&base, "length"),
            ChatRequest {
                messages: vec![ChatMessage::user_text("q")],
                ..Default::default()
            },
        )
        .await,
    );
    assert_eq!(
        events,
        vec![
            LlmEvent::TextDelta("Cut".into()),
            LlmEvent::Finish(Finish::MaxTokens)
        ]
    );
}

#[tokio::test]
async fn http_errors_carry_status_and_provider_message() {
    let (base, _) = fake_server().await;
    let request = ChatRequest {
        messages: vec![ChatMessage::user_text("q")],
        ..Default::default()
    };
    let error = client(&base, "unauthorized")
        .stream(request.clone(), CancellationToken::new())
        .await
        .err()
        .expect("401");
    assert_eq!(error.status, Some(401));
    assert_eq!(error.message, "Invalid API key");

    let error = client(&base, "teapot")
        .stream(request.clone(), CancellationToken::new())
        .await
        .err()
        .expect("418");
    assert_eq!(error.status, Some(502));
    assert_eq!(error.message, "upstream responded 418");

    let error = client(&base, "")
        .stream(request, CancellationToken::new())
        .await
        .err()
        .expect("503");
    assert_eq!(
        (error.status, error.message.as_str()),
        (Some(503), NOT_CONFIGURED)
    );
    assert!(client(&base, " ").route().await.is_none());
}

#[tokio::test]
async fn unreachable_server_is_502() {
    let request = ChatRequest {
        messages: vec![ChatMessage::user_text("q")],
        ..Default::default()
    };
    let error = client("http://127.0.0.1:9", "text")
        .stream(request, CancellationToken::new())
        .await
        .err()
        .expect("502");
    assert_eq!(error.status, Some(502));
    assert!(
        error.message.starts_with("Could not reach the text model"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn midstream_errors_end_the_stream() {
    let (base, _) = fake_server().await;
    let events = merged(
        collect(
            &client(&base, "midstream-error"),
            ChatRequest {
                messages: vec![ChatMessage::user_text("q")],
                ..Default::default()
            },
        )
        .await,
    );
    assert_eq!(
        events,
        vec![
            LlmEvent::TextDelta("Hi".into()),
            LlmEvent::Finish(Finish::Error("overloaded".into()))
        ]
    );
}

#[tokio::test]
async fn non_streamed_answers_still_work() {
    let (base, _) = fake_server().await;
    let events = collect(
        &client(&base, "plain-json"),
        ChatRequest {
            messages: vec![ChatMessage::user_text("q")],
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        events,
        vec![
            LlmEvent::TextDelta("OK".into()),
            LlmEvent::Finish(Finish::Stop)
        ]
    );
}

#[tokio::test]
async fn cancellation_ends_with_aborted() {
    let (base, _) = fake_server().await;
    let cancel = CancellationToken::new();
    let llm = client(&base, "stall");
    let mut stream = llm
        .stream(
            ChatRequest {
                messages: vec![ChatMessage::user_text("q")],
                ..Default::default()
            },
            cancel.clone(),
        )
        .await
        .expect("stream starts");
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("first event");
    assert_eq!(first, Some(LlmEvent::TextDelta("Hel".into())));
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let rest = tokio::time::timeout(Duration::from_secs(5), stream.collect::<Vec<_>>())
        .await
        .expect("stream ends after cancel");
    assert_eq!(rest, vec![LlmEvent::Finish(Finish::Aborted)]);

    // Cancelled before it starts: only the abort.
    let events = llm
        .stream(
            ChatRequest {
                messages: vec![ChatMessage::user_text("q")],
                ..Default::default()
            },
            cancel,
        )
        .await
        .expect("aborted stream")
        .collect::<Vec<_>>()
        .await;
    assert_eq!(events, vec![LlmEvent::Finish(Finish::Aborted)]);
}

#[tokio::test]
async fn connection_test_reports_success_and_failure() {
    let (base, captured) = fake_server().await;
    let http = reqwest::Client::new();

    let ok = test_connection(&http, &llm_settings(&base, "ok")).await;
    assert_eq!(ok["ok"], true, "{ok}");
    assert_eq!(ok["status"], 200);
    assert_eq!(ok["model"], "ok-2024");
    assert!(ok["latencyMs"].is_u64());
    assert!(
        ok["detail"].as_str().is_some_and(|d| d.contains("OK")),
        "{ok}"
    );
    let (_, body) = captured.last();
    assert_eq!(body["stream"], false);
    assert_eq!(body["max_tokens"], 16);
    assert_eq!(body["reasoning_effort"], "low");
    assert_eq!(body["messages"][0]["content"], "Reply with OK");

    let denied = test_connection(&http, &llm_settings(&base, "unauthorized")).await;
    assert_eq!(denied["ok"], false);
    assert_eq!(denied["status"], 401);
    assert_eq!(denied["detail"], "Invalid API key");

    let missing = test_connection(&http, &llm_settings("", "ok")).await;
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["detail"], NOT_CONFIGURED);

    let down = test_connection(&http, &llm_settings("http://127.0.0.1:9", "ok")).await;
    assert_eq!(down["ok"], false);
    assert!(down.get("status").is_none());
}

#[tokio::test]
async fn dropping_the_stream_closes_the_connection() {
    let (base, captured) = fake_server().await;
    let llm = client(&base, "endless");
    let mut stream = llm
        .stream(
            ChatRequest {
                messages: vec![ChatMessage::user_text("q")],
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect("stream starts");
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("first event");
    assert_eq!(first, Some(LlmEvent::TextDelta("Hel".into())));
    assert!(!captured.body_dropped.load(Ordering::SeqCst));
    drop(stream);
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        while !captured.body_dropped.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        closed.is_ok(),
        "the server kept streaming after the client dropped the stream"
    );
}

#[tokio::test]
async fn cut_off_and_foreign_bodies_are_errors() {
    let (base, _) = fake_server().await;
    let request = ChatRequest {
        messages: vec![ChatMessage::user_text("q")],
        ..Default::default()
    };
    let events = collect(&client(&base, "truncated"), request.clone()).await;
    assert_eq!(events.first(), Some(&LlmEvent::TextDelta("Half".into())));
    assert!(
        matches!(events.last(), Some(LlmEvent::Finish(Finish::Error(message))) if message.contains("ended before")),
        "{events:?}"
    );

    let events = collect(&client(&base, "html"), request).await;
    assert!(
        matches!(events.as_slice(), [LlmEvent::Finish(Finish::Error(message))] if message.contains("Bad gateway")),
        "{events:?}"
    );
}
