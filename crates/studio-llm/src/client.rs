//! Streaming client for an OpenAI-compatible Chat Completions endpoint.
//!
//! This replaces the DeepSeek Harness `llm` service the plugin borrowed: the
//! endpoint, key and model come from `Settings::llm` and are read again on every
//! call, so changes in the settings panel apply without a restart.
//!
//! Provider differences handled here:
//!
//! - **Output limit.** OpenAI's reasoning models reject `max_tokens`, so the
//!   OpenAI dialect sends `max_completion_tokens`; everyone else gets `max_tokens`.
//! - **Reasoning effort.** `reasoning_effort: "<id>"` in general, OpenRouter's
//!   `reasoning: { effort }` object for OpenRouter. Nothing when the settings list
//!   no efforts.
//! - **Reasoning replay.** DeepSeek's thinking mode requires the assistant's
//!   `reasoning_content` to be passed back in every later request of a
//!   conversation that uses tools (a missing field is a 400), and ignores it
//!   otherwise; Moonshot's Kimi thinking models behave the same way. OpenRouter
//!   accepts the reasoning text as `reasoning` on assistant messages. OpenAI
//!   rejects unknown message fields, so it (and any unknown provider) never gets
//!   reasoning back. See [`ReasoningReplay`].

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::stream::{self, BoxStream, StreamExt};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE};
use serde_json::{json, Map, Value};
use studio_core::llm::{
    ChatMessage, ChatRequest, ContentPart, Finish, Llm, LlmEvent, LlmStream, ModelRoute, Reasoning,
    ToolCall, NOT_CONFIGURED,
};
use studio_core::{CancellationToken, LlmSettings, SettingsStore, StudioError, StudioResult};

/// How long the client waits for response headers, and then for each new piece
/// of the stream, before it gives up. Reasoning models can think for minutes,
/// but providers send keep-alive comments while they do.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Time limit for [`test_connection`].
const TEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Output-token limit for [`test_connection`].
const TEST_MAX_TOKENS: u32 = 16;
/// Tool result sent for a call the conversation never answered (a cancelled
/// Agent turn), so the provider does not reject the history.
pub const UNANSWERED_TOOL_CALL: &str = "(no result: this tool call did not finish)";
/// Upper bound on an error body (or a non-streamed answer) read into memory.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// [`Llm`] over the Chat Completions endpoint in `Settings::llm`. Reads the
/// settings on every call, so changes apply without a restart.
#[derive(Clone)]
pub struct OpenAiCompatLlm {
    pub settings: SettingsStore,
    pub http: reqwest::Client,
}

impl OpenAiCompatLlm {
    pub fn new(settings: SettingsStore, http: reqwest::Client) -> Self {
        Self { settings, http }
    }
}

#[async_trait::async_trait]
impl Llm for OpenAiCompatLlm {
    async fn route(&self) -> Option<ModelRoute> {
        let settings = self.settings.get().await.llm;
        settings.is_configured().then(|| ModelRoute {
            provider: provider_name(&settings),
            model: settings.model.trim().to_string(),
        })
    }

    async fn stream(
        &self,
        request: ChatRequest,
        cancel: CancellationToken,
    ) -> StudioResult<LlmStream> {
        let settings = self.settings.get().await.llm;
        if !settings.is_configured() {
            return Err(StudioError::status(503, NOT_CONFIGURED));
        }
        if cancel.is_cancelled() {
            return Ok(aborted_stream());
        }
        let body = build_body(&settings, &request, true);
        let builder =
            request_builder(&self.http, &settings, &body)?.header(ACCEPT, "text/event-stream");

        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(aborted_stream()),
            sent = tokio::time::timeout(IDLE_TIMEOUT, builder.send()) => match sent {
                Err(_) => {
                    return Err(StudioError::status(
                        502,
                        format!("The text model did not answer within {} seconds", IDLE_TIMEOUT.as_secs()),
                    ))
                }
                Ok(Err(error)) => return Err(StudioError::status(502, unreachable_message(&error))),
                Ok(Ok(response)) => response,
            },
        };

        let status = response.status();
        if !status.is_success() {
            let payload = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(aborted_stream()),
                payload = read_json_body(response) => payload,
            };
            return Err(StudioError::status(
                passthrough_status(status.as_u16()),
                upstream_error_message(payload.as_ref(), status.as_u16()),
            ));
        }

        // Some servers ignore `stream: true` and answer with one JSON object.
        let is_json = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().starts_with("application/json"));
        if is_json {
            let payload = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(aborted_stream()),
                payload = read_json_body(response) => payload,
            };
            let payload = payload.unwrap_or(Value::Null);
            if payload.get("error").is_some_and(|error| !error.is_null()) {
                return Err(StudioError::status(
                    502,
                    upstream_error_message(Some(&payload), status.as_u16()),
                ));
            }
            return Ok(stream::iter(events_from_completion(&payload)).boxed());
        }

        let state = SseState::new(response.bytes_stream().boxed(), cancel);
        Ok(stream::unfold(state, SseState::next_event).boxed())
    }
}

/// Check that `settings` can answer: returns `{ ok, status?, latencyMs, detail, model? }`
/// (never an `Err` for upstream failures; `ok: false` with a readable `detail` instead).
///
/// `GET /models` is not implemented the same way everywhere, so this sends a
/// tiny non-streaming chat completion ("Reply with OK", 16 output tokens, the
/// least reasoning effort) with a 20-second limit.
pub async fn test_connection(http: &reqwest::Client, settings: &LlmSettings) -> serde_json::Value {
    if !settings.is_configured() {
        return json!({ "ok": false, "latencyMs": 0, "detail": NOT_CONFIGURED });
    }
    let model = settings.model.trim().to_string();
    let request = ChatRequest {
        messages: vec![ChatMessage::user_text("Reply with OK")],
        max_tokens: Some(TEST_MAX_TOKENS),
        reasoning: Reasoning::Least,
        ..ChatRequest::default()
    };
    let body = build_body(settings, &request, false);
    let builder = match request_builder(http, settings, &body) {
        Ok(builder) => builder,
        Err(error) => {
            return json!({ "ok": false, "latencyMs": 0, "detail": error.message, "model": model })
        }
    };

    let started = Instant::now();
    let outcome = tokio::time::timeout(TEST_TIMEOUT, async {
        let response = builder
            .send()
            .await
            .map_err(|error| unreachable_message(&error))?;
        let status = response.status().as_u16();
        Ok::<_, String>((status, read_json_body(response).await))
    })
    .await;
    let latency = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    match outcome {
        Err(_) => json!({
            "ok": false,
            "latencyMs": latency,
            "detail": format!("No answer within {} seconds", TEST_TIMEOUT.as_secs()),
            "model": model,
        }),
        Ok(Err(detail)) => {
            json!({ "ok": false, "latencyMs": latency, "detail": detail, "model": model })
        }
        Ok(Ok((status, payload))) => {
            let has_error = payload
                .as_ref()
                .and_then(|p| p.get("error"))
                .is_some_and(|e| !e.is_null());
            if !(200..300).contains(&status) || has_error {
                return json!({
                    "ok": false,
                    "status": status,
                    "latencyMs": latency,
                    "detail": upstream_error_message(payload.as_ref(), status),
                    "model": model,
                });
            }
            let answered_model = payload
                .as_ref()
                .and_then(|p| p.get("model"))
                .and_then(Value::as_str)
                .filter(|m| !m.trim().is_empty())
                .map(str::to_string)
                .unwrap_or(model);
            let reply = payload
                .as_ref()
                .and_then(|p| p.pointer("/choices/0/message/content"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let detail = if reply.is_empty() {
                format!(
                    "Connected. The model answered without text (it may have spent the {TEST_MAX_TOKENS} test tokens on reasoning)"
                )
            } else {
                format!(
                    "Connected. The model replied: {}",
                    truncate_chars(reply, 80)
                )
            };
            json!({ "ok": true, "status": status, "latencyMs": latency, "detail": detail, "model": answered_model })
        }
    }
}

// ---------------------------------------------------------------------------
// Provider dialects
// ---------------------------------------------------------------------------

/// The request shape a provider expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dialect {
    /// api.openai.com: `max_completion_tokens`.
    OpenAi,
    /// openrouter.ai: `reasoning: { effort }`.
    OpenRouter,
    /// Everyone else (DeepSeek, Moonshot, local servers, custom).
    Generic,
}

/// How earlier reasoning goes back to the provider on assistant messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReasoningReplay {
    /// Not sent (OpenAI and unknown providers may reject unknown fields).
    None,
    /// `reasoning_content` on every assistant message (DeepSeek, Moonshot).
    /// DeepSeek's thinking mode answers 400 when it is missing from a
    /// tool-using conversation, so it is sent (empty when unknown) on every
    /// assistant message; without tools DeepSeek ignores it.
    ReasoningContent,
    /// `reasoning` string on assistant messages that have reasoning (OpenRouter).
    Reasoning,
}

fn preset(settings: &LlmSettings) -> String {
    settings.preset.trim().to_ascii_lowercase()
}

/// Lowercase host of the base URL, or `""` when it does not parse.
fn host(settings: &LlmSettings) -> String {
    reqwest::Url::parse(settings.base_url.trim())
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default()
}

fn host_is(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{domain}"))
}

fn dialect(settings: &LlmSettings) -> Dialect {
    match preset(settings).as_str() {
        "openai" => Dialect::OpenAi,
        "openrouter" => Dialect::OpenRouter,
        "deepseek" => Dialect::Generic,
        _ => {
            let host = host(settings);
            if host_is(&host, "openai.com") {
                Dialect::OpenAi
            } else if host_is(&host, "openrouter.ai") {
                Dialect::OpenRouter
            } else {
                Dialect::Generic
            }
        }
    }
}

fn reasoning_replay(settings: &LlmSettings) -> ReasoningReplay {
    let preset = preset(settings);
    let host = host(settings);
    if preset == "deepseek" || host.contains("deepseek") || host.contains("moonshot") {
        ReasoningReplay::ReasoningContent
    } else if dialect(settings) == Dialect::OpenRouter {
        ReasoningReplay::Reasoning
    } else {
        ReasoningReplay::None
    }
}

/// The provider name shown in the app: `settings.provider`, else a name from
/// the preset, else from the base URL's host (`api.deepseek.com` -> `deepseek`).
fn provider_name(settings: &LlmSettings) -> String {
    let provider = settings.provider.trim();
    if !provider.is_empty() {
        return provider.to_string();
    }
    let preset = preset(settings);
    if matches!(preset.as_str(), "deepseek" | "openai" | "openrouter") {
        return preset;
    }
    let host = host(settings);
    if host.is_empty() {
        return "custom".to_string();
    }
    let is_ip = host.parse::<std::net::IpAddr>().is_ok() || host.starts_with('[');
    if is_ip || !host.contains('.') {
        return host;
    }
    let trimmed = host
        .strip_prefix("api.")
        .or_else(|| host.strip_prefix("www."))
        .unwrap_or(&host);
    trimmed
        .split('.')
        .next()
        .filter(|label| !label.is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

// ---------------------------------------------------------------------------
// Request building
// ---------------------------------------------------------------------------

/// Normalize a base URL the way the OpenAI clients do: keep a trailing slash,
/// otherwise append `/v1` unless the path already ends in `/v<n>`
/// (`normalizeBaseUrl`, lib/index.js:201-208).
pub fn normalize_base_url(raw: &str) -> StudioResult<String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(StudioError::status(400, "baseUrl is required"));
    }
    if value.ends_with('/') {
        return Ok(value.to_string());
    }
    let trimmed = value.trim_end_matches('/');
    if ends_with_version(trimmed) {
        return Ok(format!("{trimmed}/"));
    }
    Ok(format!("{trimmed}/v1/"))
}

/// True when `path` ends with `/v<digits>` (the JS regex `/\/v\d+$/`).
fn ends_with_version(path: &str) -> bool {
    let Some((_, last)) = path.rsplit_once('/') else {
        return false;
    };
    let Some(digits) = last.strip_prefix('v') else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// `{normalized base}/{path}` (`endpoint`, lib/index.js:210-213).
pub fn endpoint(base_url: &str, path: &str) -> StudioResult<String> {
    let base = normalize_base_url(base_url)?;
    Ok(format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    ))
}

/// The effort id `reasoning` selects from the configured list.
fn pick_effort(settings: &LlmSettings, reasoning: Reasoning) -> Option<String> {
    let efforts: Vec<&str> = settings
        .reasoning_efforts
        .iter()
        .map(|e| e.trim())
        .filter(|e| !e.is_empty())
        .collect();
    let chosen = match reasoning {
        Reasoning::Default => None,
        Reasoning::Least => efforts.first(),
        Reasoning::Most => efforts.last(),
    };
    chosen.map(|effort| effort.to_string())
}

/// The Chat Completions request body for `request`.
fn build_body(settings: &LlmSettings, request: &ChatRequest, stream: bool) -> Value {
    let dialect = dialect(settings);
    let replay = reasoning_replay(settings);

    let mut messages = Vec::with_capacity(request.messages.len() + 1);
    if let Some(system) = request
        .system
        .as_deref()
        .filter(|system| !system.trim().is_empty())
    {
        messages.push(json!({ "role": "system", "content": system }));
    }
    messages.extend(
        paired_tool_messages(&request.messages)
            .into_iter()
            .map(|message| message_json(&message, replay)),
    );

    let mut body = Map::new();
    body.insert(
        "model".into(),
        Value::String(settings.model.trim().to_string()),
    );
    body.insert("messages".into(), Value::Array(messages));
    body.insert("stream".into(), Value::Bool(stream));
    if let Some(max_tokens) = request.max_tokens {
        let key = if dialect == Dialect::OpenAi {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        body.insert(key.into(), json!(max_tokens));
    }
    if let Some(effort) = pick_effort(settings, request.reasoning) {
        if dialect == Dialect::OpenRouter {
            body.insert("reasoning".into(), json!({ "effort": effort }));
        } else {
            body.insert("reasoning_effort".into(), Value::String(effort));
        }
    }
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": { "name": tool.name, "description": tool.description, "parameters": tool.parameters },
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    Value::Object(body)
}

/// `messages` with tool results that Chat Completions accepts: every
/// assistant tool call is followed by a result (an unanswered call gets
/// [`UNANSWERED_TOOL_CALL`]), and results that answer no call of the
/// preceding assistant turn are dropped. Providers answer 400 otherwise; a
/// cancelled Agent turn can leave either behind in the app's history.
fn paired_tool_messages(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    fn close(open: &mut Vec<String>, out: &mut Vec<ChatMessage>) {
        out.extend(open.drain(..).map(|call_id| ChatMessage::Tool {
            call_id,
            content: UNANSWERED_TOOL_CALL.to_string(),
        }));
    }
    let mut out = Vec::with_capacity(messages.len());
    // Calls of the latest assistant turn, and those still without a result.
    let mut turn: Vec<&str> = Vec::new();
    let mut open: Vec<String> = Vec::new();
    for message in messages {
        match message {
            ChatMessage::Tool { call_id, .. } => {
                if turn.contains(&call_id.as_str()) {
                    open.retain(|id| id != call_id);
                    out.push(message.clone());
                } else {
                    tracing::debug!(
                        "text model: dropping a tool result for unknown call {call_id:?}"
                    );
                }
            }
            ChatMessage::Assistant { tool_calls, .. } => {
                close(&mut open, &mut out);
                turn = tool_calls.iter().map(|call| call.id.as_str()).collect();
                open = tool_calls.iter().map(|call| call.id.clone()).collect();
                out.push(message.clone());
            }
            ChatMessage::User { .. } => {
                close(&mut open, &mut out);
                turn.clear();
                out.push(message.clone());
            }
        }
    }
    close(&mut open, &mut out);
    out
}

/// One Chat Completions message.
fn message_json(message: &ChatMessage, replay: ReasoningReplay) -> Value {
    match message {
        ChatMessage::User { content } => {
            json!({ "role": "user", "content": user_content(content) })
        }
        ChatMessage::Assistant {
            text,
            reasoning,
            tool_calls,
        } => {
            let mut object = Map::new();
            object.insert("role".into(), "assistant".into());
            // A tool-call turn without text carries `content: null`, as the
            // providers themselves return it; several (Moonshot, Mistral) reject
            // an empty string there.
            let content = if text.is_empty() && !tool_calls.is_empty() {
                Value::Null
            } else {
                Value::String(text.clone())
            };
            object.insert("content".into(), content);
            match replay {
                ReasoningReplay::None => {}
                ReasoningReplay::ReasoningContent => {
                    object.insert(
                        "reasoning_content".into(),
                        Value::String(reasoning.clone().unwrap_or_default()),
                    );
                }
                ReasoningReplay::Reasoning => {
                    if let Some(reasoning) = reasoning.as_deref().filter(|r| !r.is_empty()) {
                        object.insert("reasoning".into(), Value::String(reasoning.to_string()));
                    }
                }
            }
            if !tool_calls.is_empty() {
                let calls: Vec<Value> = tool_calls
                    .iter()
                    .map(|call| {
                        json!({
                            "id": call.id,
                            "type": "function",
                            "function": { "name": call.name, "arguments": call.arguments },
                        })
                    })
                    .collect();
                object.insert("tool_calls".into(), Value::Array(calls));
            }
            Value::Object(object)
        }
        ChatMessage::Tool { call_id, content } => {
            json!({ "role": "tool", "tool_call_id": call_id, "content": content })
        }
    }
}

/// Text-only content goes as a plain string (every provider accepts it; some
/// text-only models reject content arrays); content with images as parts.
fn user_content(parts: &[ContentPart]) -> Value {
    if parts
        .iter()
        .all(|part| matches!(part, ContentPart::Text(_)))
    {
        let texts: Vec<&str> = parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text(text) => Some(text.as_str()),
                ContentPart::ImageUrl(_) => None,
            })
            .collect();
        return Value::String(texts.join("\n"));
    }
    let parts: Vec<Value> = parts
        .iter()
        .map(|part| match part {
            ContentPart::Text(text) => json!({ "type": "text", "text": text }),
            ContentPart::ImageUrl(url) => {
                json!({ "type": "image_url", "image_url": { "url": url } })
            }
        })
        .collect();
    Value::Array(parts)
}

/// Extra headers from settings; entries that are not valid HTTP headers are skipped.
fn extra_headers(headers: &Map<String, Value>) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let value = match value {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
            _ => continue,
        };
        match (
            HeaderName::from_bytes(name.trim().as_bytes()),
            HeaderValue::from_str(value.trim()),
        ) {
            (Ok(name), Ok(value)) => {
                map.insert(name, value);
            }
            _ => tracing::warn!("text model: skipping invalid extra header {name:?}"),
        }
    }
    map
}

/// POST `{base}/chat/completions` with the key and extra headers.
fn request_builder(
    http: &reqwest::Client,
    settings: &LlmSettings,
    body: &Value,
) -> StudioResult<reqwest::RequestBuilder> {
    let url = endpoint(&settings.base_url, "chat/completions")?;
    match reqwest::Url::parse(&url) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https") => {}
        _ => {
            return Err(StudioError::status(
                503,
                format!(
                    "The text model's base URL is not a valid http(s) address: {}",
                    settings.base_url.trim()
                ),
            ))
        }
    }
    let mut builder = http
        .post(url)
        .header(CONTENT_TYPE, "application/json")
        .body(body.to_string());
    let key = settings.api_key.trim();
    if !key.is_empty() {
        builder = builder.bearer_auth(key);
    }
    Ok(builder.headers(extra_headers(&settings.headers)))
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Statuses worth passing through to the app; everything else becomes 502.
fn passthrough_status(status: u16) -> u16 {
    match status {
        401 | 403 | 404 | 429 => status,
        _ => 502,
    }
}

/// The provider's error message (`upstreamError`, lib/index.js:302-311).
pub fn upstream_error_message(payload: Option<&Value>, status: u16) -> String {
    let non_empty = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let detail = payload.and_then(|p| p.get("error"));
    non_empty(detail)
        .or_else(|| non_empty(detail.and_then(|d| d.get("message"))))
        .or_else(|| non_empty(payload.and_then(|p| p.get("message"))))
        .or_else(|| non_empty(payload.and_then(|p| p.get("error_msg"))))
        .unwrap_or_else(|| format!("upstream responded {status}"))
}

/// A readable message for a request that never got an HTTP answer.
fn unreachable_message(error: &reqwest::Error) -> String {
    let mut message = format!("Could not reach the text model: {error}");
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        message.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    message
}

/// Read a body (bounded by [`MAX_BODY_BYTES`] and [`IDLE_TIMEOUT`]) as JSON;
/// `None` when it is not JSON or cannot be read.
async fn read_json_body(response: reqwest::Response) -> Option<Value> {
    let mut body = response.bytes_stream();
    let mut buffer = Vec::new();
    loop {
        match tokio::time::timeout(IDLE_TIMEOUT, body.next()).await {
            Ok(Some(Ok(chunk))) => {
                if buffer.len() + chunk.len() > MAX_BODY_BYTES {
                    return None;
                }
                buffer.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Ok(Some(Err(_))) | Err(_) => return None,
        }
    }
    serde_json::from_slice(&buffer).ok()
}

fn truncate_chars(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Response parsing
// ---------------------------------------------------------------------------

fn aborted_stream() -> LlmStream {
    stream::iter([LlmEvent::Finish(Finish::Aborted)]).boxed()
}

/// Map a `finish_reason`. `content_filter` is an error the user should see.
fn map_finish_reason(reason: &str) -> Finish {
    match reason {
        "length" => Finish::MaxTokens,
        "tool_calls" | "function_call" => Finish::ToolCalls,
        "content_filter" => {
            Finish::Error("The text model's provider blocked the answer (content filter)".into())
        }
        _ => Finish::Stop,
    }
}

/// A tool call being assembled from deltas.
#[derive(Debug, Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

/// Collects streamed tool-call deltas and the finish reason.
#[derive(Debug, Default)]
struct Assembler {
    /// Calls in the order they started.
    calls: Vec<PartialCall>,
    /// The delta `index` (or the position in `tool_calls` when a server sends
    /// no index) -> the entry of `calls` that index currently feeds.
    slots: HashMap<u64, usize>,
    finish: Option<Finish>,
    error: Option<String>,
}

impl Assembler {
    /// Apply one parsed SSE chunk; text and reasoning deltas go to `out` at once.
    fn apply_chunk(&mut self, chunk: &Value, out: &mut VecDeque<LlmEvent>) {
        if chunk.get("error").is_some_and(|error| !error.is_null()) {
            self.error = Some(upstream_error_message(Some(chunk), 200));
            return;
        }
        let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| {
                choices
                    .iter()
                    .find(|choice| choice.get("index").and_then(Value::as_u64).unwrap_or(0) == 0)
                    .or_else(|| choices.first())
            })
        else {
            return;
        };
        if let Some(delta) = choice.get("delta") {
            let reasoning = [delta.get("reasoning_content"), delta.get("reasoning")]
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .find(|text| !text.is_empty());
            if let Some(reasoning) = reasoning {
                out.push_back(LlmEvent::ReasoningDelta(reasoning.to_string()));
            }
            if let Some(text) = delta
                .get("content")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                out.push_back(LlmEvent::TextDelta(text.to_string()));
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for (position, call) in calls.iter().enumerate() {
                    self.apply_tool_delta(position, call);
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish = Some(map_finish_reason(reason));
        }
    }

    /// Add one `tool_calls[]` delta. Deltas are matched to a call by `index`;
    /// a delta whose `id` differs from the call already at that index starts a
    /// new call (servers that send each complete call without an `index`, or
    /// with `index: 0` for every call).
    fn apply_tool_delta(&mut self, position: usize, call: &Value) {
        let key = call
            .get("index")
            .and_then(Value::as_u64)
            .unwrap_or(position as u64);
        let id = call
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let current = self.slots.get(&key).copied().filter(|&at| {
            let existing = &self.calls[at].id;
            match id {
                None => true,
                Some(id) => existing.is_empty() || existing == id,
            }
        });
        let at = match current {
            Some(at) => at,
            None => {
                self.calls.push(PartialCall::default());
                let at = self.calls.len() - 1;
                self.slots.insert(key, at);
                at
            }
        };
        let entry = &mut self.calls[at];
        if let Some(id) = id {
            if entry.id.is_empty() {
                entry.id = id.to_string();
            }
        }
        let function = call.get("function");
        if let Some(name) = function
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
        {
            if entry.name.is_empty() {
                entry.name = name.to_string();
            }
        }
        match function.and_then(|f| f.get("arguments")) {
            Some(Value::String(part)) => entry.arguments.push_str(part),
            // A few servers send the arguments as an object in one piece.
            Some(value @ Value::Object(_)) => entry.arguments.push_str(&value.to_string()),
            _ => {}
        }
    }

    /// Push the assembled tool calls and the final `Finish` event.
    fn finish_into(&mut self, out: &mut VecDeque<LlmEvent>) {
        if let Some(message) = self.error.take() {
            out.push_back(LlmEvent::Finish(Finish::Error(message)));
            return;
        }
        let mut emitted = 0usize;
        self.slots.clear();
        for call in std::mem::take(&mut self.calls) {
            if call.name.is_empty() {
                continue;
            }
            let id = if call.id.is_empty() {
                format!("call_{}", uuid::Uuid::new_v4().simple())
            } else {
                call.id
            };
            // Empty arguments are not valid JSON; providers reject them on replay.
            let arguments = if call.arguments.trim().is_empty() {
                "{}".to_string()
            } else {
                call.arguments
            };
            out.push_back(LlmEvent::ToolCall(ToolCall {
                id,
                name: call.name,
                arguments,
            }));
            emitted += 1;
        }
        let finish = match self.finish.take() {
            Some(Finish::Stop) | None if emitted > 0 => Finish::ToolCalls,
            Some(finish) => finish,
            None => Finish::Stop,
        };
        out.push_back(LlmEvent::Finish(finish));
    }
}

impl Assembler {
    /// Apply a whole non-streamed completion (`choices[0].message`) as if it
    /// had arrived as one delta.
    fn apply_completion(&mut self, payload: &Value, out: &mut VecDeque<LlmEvent>) {
        if payload.get("error").is_some_and(|error| !error.is_null()) {
            self.error = Some(upstream_error_message(Some(payload), 200));
            return;
        }
        let Some(choice) = payload.pointer("/choices/0") else {
            return;
        };
        let message = choice.get("message").cloned().unwrap_or(Value::Null);
        let mut delta = message.clone();
        if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
            let indexed: Vec<Value> = calls
                .iter()
                .enumerate()
                .map(|(index, call)| {
                    let mut call = call.clone();
                    if let Value::Object(object) = &mut call {
                        object.insert("index".into(), json!(index));
                    }
                    call
                })
                .collect();
            if let Value::Object(object) = &mut delta {
                object.insert("tool_calls".into(), Value::Array(indexed));
            }
        }
        let synthetic = json!({ "choices": [{ "index": 0, "delta": delta, "finish_reason": choice.get("finish_reason") }] });
        self.apply_chunk(&synthetic, out);
    }
}

/// Events for a non-streamed completion (servers that ignore `stream: true`).
fn events_from_completion(payload: &Value) -> Vec<LlmEvent> {
    let mut out = VecDeque::new();
    let mut assembler = Assembler::default();
    assembler.apply_completion(payload, &mut out);
    assembler.finish_into(&mut out);
    out.into()
}

/// State of a streamed answer, driven by [`stream::unfold`]. Dropping the
/// stream drops the HTTP response and with it the connection.
struct SseState {
    body: BoxStream<'static, reqwest::Result<Bytes>>,
    cancel: CancellationToken,
    /// Bytes of an unfinished line.
    line: Vec<u8>,
    /// `data:` lines of the current event that did not parse on their own.
    data: String,
    pending: VecDeque<LlmEvent>,
    assembler: Assembler,
    /// The body ended or `[DONE]` arrived; only the final events remain.
    reading_done: bool,
    /// The `Finish` event has been queued.
    finished: bool,
    /// `data: [DONE]` arrived.
    saw_done: bool,
    /// At least one `data:` line arrived (the body really is an event stream).
    saw_data: bool,
    /// The body so far while no `data:` line has arrived, to read servers
    /// that answer with plain JSON under another content type. `None` once it
    /// outgrew [`MAX_BODY_BYTES`] or a `data:` line arrived.
    raw: Option<Vec<u8>>,
}

impl SseState {
    fn new(body: BoxStream<'static, reqwest::Result<Bytes>>, cancel: CancellationToken) -> Self {
        Self {
            body,
            cancel,
            line: Vec::new(),
            data: String::new(),
            pending: VecDeque::new(),
            assembler: Assembler::default(),
            reading_done: false,
            finished: false,
            saw_done: false,
            saw_data: false,
            raw: Some(Vec::new()),
        }
    }

    async fn next_event(mut self) -> Option<(LlmEvent, Self)> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Some((event, self));
            }
            if self.finished {
                return None;
            }
            if self.reading_done || self.assembler.error.is_some() {
                self.assembler.finish_into(&mut self.pending);
                self.finished = true;
                continue;
            }
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => self.fail(Finish::Aborted),
                next = tokio::time::timeout(IDLE_TIMEOUT, self.body.next()) => match next {
                    Err(_) => self.fail(Finish::Error(format!(
                        "The text model stopped sending data for {} seconds",
                        IDLE_TIMEOUT.as_secs()
                    ))),
                    Ok(None) => {
                        self.end_of_body();
                        self.reading_done = true;
                    }
                    Ok(Some(Err(error))) => {
                        self.fail(Finish::Error(format!("The connection to the text model broke: {error}")))
                    }
                    Ok(Some(Ok(bytes))) => self.feed(&bytes),
                },
            }
        }
    }

    /// End the stream with `finish` (no tool calls are emitted).
    fn fail(&mut self, finish: Finish) {
        self.pending.push_back(LlmEvent::Finish(finish));
        self.finished = true;
    }

    /// True once nothing more should be read from the body.
    fn stop_reading(&self) -> bool {
        self.reading_done || self.finished || self.assembler.error.is_some()
    }

    fn feed(&mut self, bytes: &[u8]) {
        if !self.saw_data {
            if let Some(raw) = &mut self.raw {
                if raw.len() + bytes.len() <= MAX_BODY_BYTES {
                    raw.extend_from_slice(bytes);
                } else {
                    self.raw = None;
                }
            }
        }
        let mut rest = bytes;
        while let Some(position) = rest.iter().position(|&b| b == b'\n') {
            self.line.extend_from_slice(&rest[..position]);
            rest = &rest[position + 1..];
            let line = std::mem::take(&mut self.line);
            self.process_line(&line);
            if self.stop_reading() {
                return;
            }
        }
        if self.line.len() + rest.len() > MAX_BODY_BYTES {
            self.fail(Finish::Error(format!(
                "The text model sent a stream line longer than {} MB",
                MAX_BODY_BYTES / (1024 * 1024)
            )));
            return;
        }
        self.line.extend_from_slice(rest);
    }

    fn end_of_body(&mut self) {
        if !self.line.is_empty() {
            let line = std::mem::take(&mut self.line);
            self.process_line(&line);
        }
        self.dispatch_data();
        if self.saw_done || self.assembler.finish.is_some() || self.assembler.error.is_some() {
            return;
        }
        if self.saw_data {
            // Neither `finish_reason` nor `[DONE]`: the answer was cut off.
            self.assembler.error =
                Some("The text model's answer ended before it was complete (the connection closed early)".into());
            return;
        }
        // Not an event stream at all: maybe plain JSON under another content type.
        let raw = self.raw.take().unwrap_or_default();
        match serde_json::from_slice::<Value>(&raw) {
            Ok(payload)
                if payload.get("error").is_some_and(|e| !e.is_null())
                    || payload.get("choices").is_some() =>
            {
                self.assembler.apply_completion(&payload, &mut self.pending);
                if self.assembler.error.is_none() && self.assembler.finish.is_none() {
                    self.assembler.finish = Some(Finish::Stop);
                }
            }
            _ => {
                let text = String::from_utf8_lossy(&raw);
                let snippet = truncate_chars(text.trim(), 200);
                self.assembler.error = Some(if snippet.is_empty() {
                    "The text model returned an empty answer".to_string()
                } else {
                    format!(
                        "The text model's server did not send a Chat Completions stream: {snippet}"
                    )
                });
            }
        }
    }

    fn process_line(&mut self, raw: &[u8]) {
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        let line = String::from_utf8_lossy(raw);
        if line.is_empty() {
            self.dispatch_data();
            return;
        }
        if line.starts_with(':') {
            return; // comment / keep-alive
        }
        let Some(value) = line.strip_prefix("data:") else {
            return; // event:, id:, retry: carry nothing we use
        };
        if !self.saw_data {
            self.saw_data = true;
            self.raw = None;
        }
        let value = value.strip_prefix(' ').unwrap_or(value);
        if self.data.is_empty() {
            // Most servers send one JSON object per `data:` line; handle it at once so
            // servers that omit the blank separator line still work.
            if value.trim() == "[DONE]" {
                self.saw_done = true;
                self.reading_done = true;
                return;
            }
            if let Ok(chunk) = serde_json::from_str::<Value>(value) {
                self.assembler.apply_chunk(&chunk, &mut self.pending);
                return;
            }
        } else {
            self.data.push('\n');
        }
        if self.data.len() + value.len() > MAX_BODY_BYTES {
            self.fail(Finish::Error(format!(
                "The text model sent a stream event longer than {} MB",
                MAX_BODY_BYTES / (1024 * 1024)
            )));
            return;
        }
        self.data.push_str(value);
    }

    fn dispatch_data(&mut self) {
        if self.data.is_empty() {
            return;
        }
        let data = std::mem::take(&mut self.data);
        if data.trim() == "[DONE]" {
            self.saw_done = true;
            self.reading_done = true;
            return;
        }
        match serde_json::from_str::<Value>(&data) {
            Ok(chunk) => self.assembler.apply_chunk(&chunk, &mut self.pending),
            Err(error) => tracing::debug!("text model: skipping unreadable stream event ({error})"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use studio_core::llm::ToolSpec;

    fn settings(preset: &str, base: &str) -> LlmSettings {
        LlmSettings {
            preset: preset.into(),
            base_url: base.into(),
            model: "m".into(),
            reasoning_efforts: vec!["low".into(), "medium".into(), "high".into()],
            ..LlmSettings::default()
        }
    }

    #[test]
    fn normalizes_base_urls_like_the_plugin() {
        assert_eq!(
            normalize_base_url("https://api.deepseek.com").unwrap(),
            "https://api.deepseek.com/v1/"
        );
        assert_eq!(
            normalize_base_url(" https://x.ai/v2 ").unwrap(),
            "https://x.ai/v2/"
        );
        assert_eq!(
            normalize_base_url("https://openrouter.ai/api/v1").unwrap(),
            "https://openrouter.ai/api/v1/"
        );
        assert_eq!(
            normalize_base_url("https://x.ai/custom/").unwrap(),
            "https://x.ai/custom/"
        );
        assert!(normalize_base_url("  ").is_err());
        assert_eq!(
            endpoint("https://x.ai/custom/", "/chat/completions").unwrap(),
            "https://x.ai/custom/chat/completions"
        );
        assert_eq!(
            endpoint("http://localhost:11434", "models").unwrap(),
            "http://localhost:11434/v1/models"
        );
    }

    #[test]
    fn derives_provider_names() {
        let mut s = settings("custom", "https://api.together.xyz/v1");
        assert_eq!(provider_name(&s), "together");
        s.base_url = "http://127.0.0.1:8080".into();
        assert_eq!(provider_name(&s), "127.0.0.1");
        s.base_url = "http://localhost:11434/v1".into();
        assert_eq!(provider_name(&s), "localhost");
        s.preset = "deepseek".into();
        assert_eq!(provider_name(&s), "deepseek");
        s.provider = " My Lab ".into();
        assert_eq!(provider_name(&s), "My Lab");
    }

    #[test]
    fn body_follows_each_dialect() {
        let request = ChatRequest {
            system: Some("sys".into()),
            messages: vec![
                ChatMessage::user_text("hi"),
                ChatMessage::Assistant {
                    text: String::new(),
                    reasoning: Some("think".into()),
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "f".into(),
                        arguments: "{}".into(),
                    }],
                },
                ChatMessage::Tool {
                    call_id: "c1".into(),
                    content: "done".into(),
                },
            ],
            max_tokens: Some(100),
            reasoning: Reasoning::Least,
            tools: vec![ToolSpec {
                name: "f".into(),
                description: "d".into(),
                parameters: json!({"type":"object"}),
            }],
        };

        let openai = build_body(
            &settings("openai", "https://api.openai.com/v1"),
            &request,
            true,
        );
        assert_eq!(openai["max_completion_tokens"], 100);
        assert!(openai.get("max_tokens").is_none());
        assert_eq!(openai["reasoning_effort"], "low");
        assert!(openai["messages"][2].get("reasoning_content").is_none());
        assert!(openai["messages"][2].get("reasoning").is_none());
        assert_eq!(
            openai["messages"][0],
            json!({"role":"system","content":"sys"})
        );
        assert_eq!(openai["messages"][1], json!({"role":"user","content":"hi"}));
        assert_eq!(
            openai["messages"][2]["tool_calls"][0]["function"]["name"],
            "f"
        );
        assert_eq!(
            openai["messages"][3],
            json!({"role":"tool","tool_call_id":"c1","content":"done"})
        );
        assert_eq!(openai["tools"][0]["type"], "function");
        assert_eq!(
            openai["tools"][0]["function"]["parameters"]["type"],
            "object"
        );

        let deepseek = build_body(
            &settings("deepseek", "https://api.deepseek.com"),
            &request,
            true,
        );
        assert_eq!(deepseek["max_tokens"], 100);
        assert_eq!(deepseek["messages"][2]["reasoning_content"], "think");

        let openrouter = build_body(
            &settings("openrouter", "https://openrouter.ai/api/v1"),
            &request,
            true,
        );
        assert_eq!(openrouter["reasoning"], json!({"effort":"low"}));
        assert!(openrouter.get("reasoning_effort").is_none());
        assert_eq!(openrouter["messages"][2]["reasoning"], "think");

        let mut none = settings("custom", "http://localhost:1234");
        none.reasoning_efforts.clear();
        let custom = build_body(
            &none,
            &ChatRequest {
                reasoning: Reasoning::Most,
                ..request.clone()
            },
            false,
        );
        assert!(custom.get("reasoning_effort").is_none() && custom.get("reasoning").is_none());
        assert!(custom["messages"][2].get("reasoning_content").is_none());
        assert_eq!(custom["stream"], false);

        let most = build_body(
            &settings("custom", "http://h"),
            &ChatRequest {
                reasoning: Reasoning::Most,
                ..request
            },
            true,
        );
        assert_eq!(most["reasoning_effort"], "high");
    }

    #[test]
    fn images_use_content_parts() {
        let content = user_content(&[
            ContentPart::Text("look".into()),
            ContentPart::ImageUrl("data:image/png;base64,AA".into()),
        ]);
        assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,AA");
        assert_eq!(content[0], json!({"type":"text","text":"look"}));
    }

    #[test]
    fn extracts_upstream_errors_like_the_plugin() {
        assert_eq!(
            upstream_error_message(Some(&json!({"error":"plain"})), 400),
            "plain"
        );
        assert_eq!(
            upstream_error_message(Some(&json!({"error":{"message":"nested"}})), 400),
            "nested"
        );
        assert_eq!(
            upstream_error_message(Some(&json!({"message":"top"})), 400),
            "top"
        );
        assert_eq!(
            upstream_error_message(Some(&json!({"error_msg":"baidu"})), 400),
            "baidu"
        );
        assert_eq!(upstream_error_message(None, 500), "upstream responded 500");
        assert_eq!(passthrough_status(401), 401);
        assert_eq!(passthrough_status(400), 502);
        assert_eq!(passthrough_status(500), 502);
    }

    /// Run the SSE reader over `chunks` as if they came from the network.
    async fn sse_events(chunks: &[&[u8]]) -> Vec<LlmEvent> {
        let owned: Vec<reqwest::Result<Bytes>> = chunks
            .iter()
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        let state = SseState::new(stream::iter(owned).boxed(), CancellationToken::new());
        stream::unfold(state, SseState::next_event).collect().await
    }

    fn chunk(delta: Value, finish: Value) -> String {
        format!(
            "data: {}\n\n",
            json!({ "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }] })
        )
    }

    #[tokio::test]
    async fn sse_handles_crlf_multiline_data_and_split_utf8() {
        let text = format!(
            ": ping\r\n\r\nevent: message\r\ndata: {{\"choices\":[{{\"index\":0,\r\ndata: \"delta\":{{\"content\":\"h\u{e9}\u{1F600}\"}}}}]}}\r\n\r\n{}data: [DONE]\r\n\r\n",
            chunk(json!({}), json!("stop"))
        );
        let bytes = text.as_bytes();
        // Cut inside the CRLF pair and inside the 4-byte emoji.
        let emoji = text.find('\u{1F600}').expect("emoji");
        let cr = text.find('\r').expect("cr");
        let pieces: Vec<&[u8]> = vec![
            &bytes[..=cr],
            &bytes[cr + 1..emoji + 2],
            &bytes[emoji + 2..],
        ];
        assert_eq!(
            sse_events(&pieces).await,
            vec![
                LlmEvent::TextDelta("h\u{e9}\u{1F600}".into()),
                LlmEvent::Finish(Finish::Stop)
            ]
        );
    }

    #[tokio::test]
    async fn sse_cut_off_without_finish_is_an_error() {
        let text = chunk(json!({ "content": "Half an ans" }), Value::Null);
        let events = sse_events(&[text.as_bytes()]).await;
        assert_eq!(events[0], LlmEvent::TextDelta("Half an ans".into()));
        assert!(
            matches!(&events[1], LlmEvent::Finish(Finish::Error(message)) if message.contains("ended before")),
            "{events:?}"
        );
        // An empty 200 body is not a successful empty answer either.
        assert!(matches!(
            sse_events(&[]).await.as_slice(),
            [LlmEvent::Finish(Finish::Error(_))]
        ));
        // `[DONE]` alone (no finish_reason) is a complete answer.
        let done = format!("{text}data: [DONE]\n\n");
        assert_eq!(
            sse_events(&[done.as_bytes()]).await.last(),
            Some(&LlmEvent::Finish(Finish::Stop))
        );
    }

    #[tokio::test]
    async fn sse_tool_calls_without_index_stay_apart() {
        // Some servers send each complete call in its own chunk, with no `index`.
        let first = chunk(
            json!({ "tool_calls": [{ "id": "a", "type": "function", "function": { "name": "f", "arguments": "{\"x\":1}" } }] }),
            Value::Null,
        );
        let second = chunk(
            json!({ "tool_calls": [{ "id": "b", "type": "function", "function": { "name": "g", "arguments": "{\"y\":2}" } }] }),
            json!("tool_calls"),
        );
        let text = format!("{first}{second}data: [DONE]\n\n");
        assert_eq!(
            sse_events(&[text.as_bytes()]).await,
            vec![
                LlmEvent::ToolCall(ToolCall {
                    id: "a".into(),
                    name: "f".into(),
                    arguments: "{\"x\":1}".into()
                }),
                LlmEvent::ToolCall(ToolCall {
                    id: "b".into(),
                    name: "g".into(),
                    arguments: "{\"y\":2}".into()
                }),
                LlmEvent::Finish(Finish::ToolCalls),
            ]
        );
    }

    #[tokio::test]
    async fn sse_stops_at_an_error_event() {
        let text = format!(
            "{}data: {{\"error\":{{\"message\":\"overloaded\"}}}}\n\n{}",
            chunk(json!({ "content": "a" }), Value::Null),
            chunk(json!({ "content": "after the error" }), json!("stop"))
        );
        assert_eq!(
            sse_events(&[text.as_bytes()]).await,
            vec![
                LlmEvent::TextDelta("a".into()),
                LlmEvent::Finish(Finish::Error("overloaded".into()))
            ]
        );
    }

    #[tokio::test]
    async fn sse_reads_plain_json_bodies_sent_with_another_type() {
        let error = "{\n  \"error\": {\n    \"message\": \"quota exceeded\"\n  }\n}\n";
        assert_eq!(
            sse_events(&[error.as_bytes()]).await,
            vec![LlmEvent::Finish(Finish::Error("quota exceeded".into()))]
        );
        let answer = "{\"choices\":[{\"index\":0,\"finish_reason\":\"stop\",\"message\":{\"content\":\"OK\"}}]}";
        assert_eq!(
            sse_events(&[answer.as_bytes()]).await,
            vec![
                LlmEvent::TextDelta("OK".into()),
                LlmEvent::Finish(Finish::Stop)
            ]
        );
    }

    #[tokio::test]
    async fn sse_rejects_an_endless_line() {
        let big = vec![b'x'; 1024 * 1024];
        let pieces: Vec<&[u8]> = vec![big.as_slice(); 20];
        assert!(matches!(
            sse_events(&pieces).await.as_slice(),
            [LlmEvent::Finish(Finish::Error(_))]
        ));
    }

    #[test]
    fn unanswered_and_orphan_tool_messages_are_repaired() {
        // A cancelled Agent turn can leave a call without its output, or an
        // output whose call was dropped; providers answer 400 to both.
        let call = |id: &str| ToolCall {
            id: id.into(),
            name: "f".into(),
            arguments: "{}".into(),
        };
        let request = ChatRequest {
            messages: vec![
                ChatMessage::user_text("go"),
                ChatMessage::Assistant {
                    text: String::new(),
                    reasoning: None,
                    tool_calls: vec![call("a"), call("b")],
                },
                ChatMessage::Tool {
                    call_id: "b".into(),
                    content: "done".into(),
                },
                ChatMessage::Tool {
                    call_id: "zzz".into(),
                    content: "orphan".into(),
                },
                ChatMessage::user_text("again"),
                ChatMessage::Assistant {
                    text: "last".into(),
                    reasoning: None,
                    tool_calls: vec![call("c")],
                },
            ],
            ..ChatRequest::default()
        };
        let body = build_body(
            &settings("openai", "https://api.openai.com/v1"),
            &request,
            true,
        );
        let roles: Vec<(&str, Option<&str>)> = body["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .map(|m| (m["role"].as_str().unwrap_or(""), m["tool_call_id"].as_str()))
            .collect();
        assert_eq!(
            roles,
            vec![
                ("user", None),
                ("assistant", None),
                ("tool", Some("b")),
                ("tool", Some("a")),
                ("user", None),
                ("assistant", None),
                ("tool", Some("c")),
            ]
        );
        assert_eq!(body["messages"][2]["content"], "done");
        assert_eq!(body["messages"][3]["content"], UNANSWERED_TOOL_CALL);
    }

    #[test]
    fn assistant_tool_turn_without_text_has_null_content() {
        let message = message_json(
            &ChatMessage::Assistant {
                text: String::new(),
                reasoning: None,
                tool_calls: vec![ToolCall {
                    id: "c".into(),
                    name: "f".into(),
                    arguments: "{}".into(),
                }],
            },
            ReasoningReplay::None,
        );
        assert_eq!(message["content"], Value::Null);
        assert!(message
            .as_object()
            .is_some_and(|o| o.contains_key("content")));
    }

    #[test]
    fn non_streamed_completion_becomes_events() {
        let events = events_from_completion(&json!({
            "choices": [{ "index": 0, "finish_reason": "tool_calls", "message": {
                "content": "ok", "reasoning_content": "r",
                "tool_calls": [{ "id": "c", "type": "function", "function": { "name": "f", "arguments": "{\"a\":1}" } }]
            }}]
        }));
        assert_eq!(
            events,
            vec![
                LlmEvent::ReasoningDelta("r".into()),
                LlmEvent::TextDelta("ok".into()),
                LlmEvent::ToolCall(ToolCall {
                    id: "c".into(),
                    name: "f".into(),
                    arguments: "{\"a\":1}".into()
                }),
                LlmEvent::Finish(Finish::ToolCalls),
            ]
        );
    }
}
