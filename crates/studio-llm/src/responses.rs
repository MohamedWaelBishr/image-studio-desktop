//! OpenAI Responses API look-alike over [`Llm`] (port of the plugin's `lib/agent-llm.js`).
//!
//! The app's Agent mode ("hybrid") talks to a Responses API text model and sends
//! image work to a separate image profile. This module lets the text side run on
//! the configured text model, while images go to the Codex CLI bridge. Only what
//! the Agent uses is implemented: `instructions`, `input` (messages,
//! `function_call`, `function_call_output`, `reasoning`), function `tools`.
//! Streaming to the app is the route's job: it passes `text_deltas`.

use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use base64::engine::DecodePaddingMode;
use base64::Engine as _;
use futures::StreamExt;
use serde_json::{json, Map, Value};
use studio_core::llm::{
    ChatMessage, ChatRequest, ContentPart, Finish, Llm, LlmEvent, ToolCall, ToolSpec,
    NOT_CONFIGURED,
};
use studio_core::util::unix_seconds;
use studio_core::{CancellationToken, StudioError, StudioResult};
use tokio::sync::mpsc::UnboundedSender;

/// Placeholder sent instead of image bytes (agent-llm.js:12): the Agent's text
/// model works from the ref ids and prompts next to each image.
pub const IMAGE_PLACEHOLDER: &str =
    "[image attached; this text model cannot see image pixels, use the ref ids and prompts next to it]";

/// Prefix of `encrypted_content` on reasoning items this bridge produced.
/// Kept byte-for-byte so conversations saved by the plugin replay here.
pub const REASONING_PREFIX: &str = "dsh-reasoning:";

/// Node's `Buffer.from(s, 'base64')` accepts missing or extra padding and
/// ignores trailing bits; this engine does the same.
const LENIENT_BASE64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// Pack reasoning text so the app can replay it (it keeps unknown output items verbatim).
pub fn encode_reasoning(text: &str) -> String {
    format!("{REASONING_PREFIX}{}", STANDARD.encode(text.as_bytes()))
}

/// Unpack [`encode_reasoning`]; anything else (or a non-string) gives `""`.
pub fn decode_reasoning(value: &Value) -> String {
    let Some(encoded) = value
        .as_str()
        .and_then(|text| text.strip_prefix(REASONING_PREFIX))
    else {
        return String::new();
    };
    // Like Node: accept the URL-safe alphabet and skip characters outside base64.
    let cleaned: String = encoded
        .chars()
        .filter_map(|c| match c {
            '-' => Some('+'),
            '_' => Some('/'),
            c if c.is_ascii_alphanumeric() || c == '+' || c == '/' => Some(c),
            _ => None,
        })
        .collect();
    // A dangling single character carries no full byte; Node drops it.
    let usable = if cleaned.len() % 4 == 1 {
        &cleaned[..cleaned.len() - 1]
    } else {
        &cleaned[..]
    };
    match LENIENT_BASE64.decode(usable) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::new(),
    }
}

/// JavaScript `String(value)` for the scalar ids the app sends.
fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => match number.as_f64() {
            // JavaScript prints whole floats without a fraction (`String(8.0)` is "8").
            Some(float)
                if !number.is_i64()
                    && !number.is_u64()
                    && float.fract() == 0.0
                    && float.abs() < 1e21 =>
            {
                format!("{float:.0}")
            }
            _ => number.to_string(),
        },
        Value::Bool(flag) => flag.to_string(),
        Value::Null => "null".to_string(),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    js_string(item)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// `a ?? b` over JSON: the first value that is present and not null.
fn coalesce<'a>(values: &[Option<&'a Value>]) -> Option<&'a Value> {
    values
        .iter()
        .flatten()
        .copied()
        .find(|value| !value.is_null())
}

/// Text of a message's `content` (`textOf`, agent-llm.js:15-26).
fn text_of(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => {
            let mut texts: Vec<String> = Vec::new();
            for part in parts {
                let Some(part) = part.as_object() else {
                    continue;
                };
                let kind = part.get("type").and_then(Value::as_str);
                match kind {
                    Some("input_text" | "output_text" | "text") => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            texts.push(text.to_string());
                        }
                    }
                    Some("refusal") => {
                        if let Some(text) = part.get("refusal").and_then(Value::as_str) {
                            texts.push(text.to_string());
                        }
                    }
                    Some("input_image") => texts.push(IMAGE_PLACEHOLDER.to_string()),
                    _ => {}
                }
            }
            texts.join("\n")
        }
        _ => String::new(),
    }
}

/// One block of an assistant turn being collected from consecutive items.
enum Block {
    Text(String),
    Reasoning(String),
    Call(ToolCall),
}

/// Convert a Responses API request body into a [`ChatRequest`]
/// (`responsesToDsh`, agent-llm.js:48-117).
///
/// - `instructions` and `system`/`developer` messages join into the system prompt.
/// - Consecutive assistant text, decoded reasoning and `function_call` items form
///   one assistant message; it is dropped unless it has a tool call or visible text.
/// - `function_call_output` becomes a tool message (`(empty)` for an empty output).
/// - Images become [`IMAGE_PLACEHOLDER`]; `web_search_call`, `image_generation_call`
///   and other item types are skipped (the text model cannot replay them).
/// - Only `function` tools are forwarded.
pub fn responses_to_chat(body: &Value) -> ChatRequest {
    let mut system_parts: Vec<String> = Vec::new();
    if let Some(instructions) = body.get("instructions").and_then(Value::as_str) {
        if !instructions.trim().is_empty() {
            system_parts.push(instructions.trim().to_string());
        }
    }
    let items: Vec<Value> = match body.get("input") {
        Some(Value::String(text)) => vec![json!({ "role": "user", "content": text })],
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };

    let mut messages: Vec<ChatMessage> = Vec::new();
    let mut assistant: Option<Vec<Block>> = None;

    fn flush(assistant: &mut Option<Vec<Block>>, messages: &mut Vec<ChatMessage>) {
        let Some(blocks) = assistant.take() else {
            return;
        };
        let keep = blocks.iter().any(|block| match block {
            Block::Call(_) => true,
            Block::Text(text) => !text.trim().is_empty(),
            Block::Reasoning(_) => false,
        });
        if !keep {
            return;
        }
        let mut texts = Vec::new();
        let mut reasoning = Vec::new();
        let mut tool_calls = Vec::new();
        for block in blocks {
            match block {
                Block::Text(text) => texts.push(text),
                Block::Reasoning(text) => reasoning.push(text),
                Block::Call(call) => tool_calls.push(call),
            }
        }
        messages.push(ChatMessage::Assistant {
            text: texts.join("\n"),
            reasoning: if reasoning.is_empty() {
                None
            } else {
                Some(reasoning.join("\n"))
            },
            tool_calls,
        });
    }

    for item in &items {
        let Some(object) = item.as_object() else {
            continue;
        };
        let role = object.get("role");
        let kind = match coalesce(&[object.get("type")]) {
            Some(kind) => kind.as_str(),
            None if role.is_some_and(is_truthy) => Some("message"),
            None => None,
        };
        match kind {
            Some("message") => {
                let text = text_of(object.get("content"));
                match role.and_then(Value::as_str) {
                    Some("assistant") => {
                        if !text.trim().is_empty() {
                            assistant
                                .get_or_insert_with(Vec::new)
                                .push(Block::Text(text));
                        }
                    }
                    Some("system" | "developer") => {
                        if !text.trim().is_empty() {
                            system_parts.push(text.trim().to_string());
                        }
                    }
                    _ => {
                        if !text.trim().is_empty() {
                            flush(&mut assistant, &mut messages);
                            messages.push(ChatMessage::User {
                                content: vec![ContentPart::Text(text)],
                            });
                        }
                    }
                }
            }
            Some("reasoning") => {
                let text =
                    decode_reasoning(object.get("encrypted_content").unwrap_or(&Value::Null));
                if !text.is_empty() {
                    assistant
                        .get_or_insert_with(Vec::new)
                        .push(Block::Reasoning(text));
                }
            }
            Some("function_call") => {
                let id = coalesce(&[object.get("call_id"), object.get("id")])
                    .map(js_string)
                    .unwrap_or_default();
                let Some(name) = object.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if id.is_empty() {
                    continue;
                }
                let arguments = match object.get("arguments") {
                    Some(Value::String(arguments)) => arguments.clone(),
                    Some(value) if !value.is_null() => value.to_string(),
                    _ => "{}".to_string(),
                };
                assistant
                    .get_or_insert_with(Vec::new)
                    .push(Block::Call(ToolCall {
                        id,
                        name: name.to_string(),
                        arguments,
                    }));
            }
            Some("function_call_output") => {
                flush(&mut assistant, &mut messages);
                let call_id = coalesce(&[object.get("call_id")])
                    .map(js_string)
                    .unwrap_or_default();
                if call_id.is_empty() {
                    continue;
                }
                let output = match object.get("output") {
                    Some(Value::String(output)) => output.clone(),
                    other => {
                        let text = text_of(other);
                        if text.is_empty() {
                            // JSON.stringify(item.output ?? '')
                            coalesce(&[other])
                                .map(Value::to_string)
                                .unwrap_or_else(|| "\"\"".to_string())
                        } else {
                            text
                        }
                    }
                };
                let content = if output.is_empty() {
                    "(empty)".to_string()
                } else {
                    output
                };
                messages.push(ChatMessage::Tool { call_id, content });
            }
            _ => {}
        }
    }
    flush(&mut assistant, &mut messages);

    let tools = body
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter(|tool| tool.get("type").and_then(Value::as_str) == Some("function"))
                .filter_map(|tool| {
                    let name = tool.get("name").and_then(Value::as_str)?;
                    let parameters = match tool.get("parameters") {
                        Some(value @ (Value::Object(_) | Value::Array(_))) => value.clone(),
                        _ => json!({ "type": "object", "properties": {} }),
                    };
                    Some(ToolSpec {
                        name: name.to_string(),
                        description: tool
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        parameters,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let system = system_parts.join("\n\n");
    ChatRequest {
        system: if system.is_empty() {
            None
        } else {
            Some(system)
        },
        messages,
        tools,
        ..ChatRequest::default()
    }
}

/// JavaScript truthiness for a JSON value.
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4())
}

/// Run one Responses API request body and return a Responses API response
/// object. When `text_deltas` is set, every streamed text delta is sent to it
/// (`runResponses`, agent-llm.js:123-212).
///
/// Errors: 503 [`NOT_CONFIGURED`] without a text model, 400 when the body has no
/// messages, 499 when cancelled, 502 when the model fails or runs out of output
/// tokens before producing anything. Errors from [`Llm::stream`] pass through.
pub async fn run_responses(
    llm: &dyn Llm,
    body: &Value,
    cancel: CancellationToken,
    text_deltas: Option<UnboundedSender<String>>,
) -> StudioResult<Value> {
    let route = llm
        .route()
        .await
        .filter(|route| !route.provider.is_empty() && !route.model.is_empty())
        .ok_or_else(|| StudioError::status(503, NOT_CONFIGURED))?;
    let request = responses_to_chat(body);
    if request.messages.is_empty() {
        return Err(StudioError::status(400, "Request has no messages"));
    }

    let mut stream = llm.stream(request, cancel.clone()).await?;
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    let mut finish: Option<Finish> = None;
    while let Some(event) = stream.next().await {
        match event {
            LlmEvent::TextDelta(delta) => {
                if !delta.is_empty() {
                    if let Some(sender) = &text_deltas {
                        // The receiver going away only means nobody is listening.
                        let _ = sender.send(delta.clone());
                    }
                }
                text.push_str(&delta);
            }
            LlmEvent::ReasoningDelta(delta) => reasoning.push_str(&delta),
            LlmEvent::ToolCall(call) => tool_calls.push(call),
            LlmEvent::Finish(reason) => {
                finish = Some(reason);
                break;
            }
        }
    }
    drop(stream);

    match &finish {
        Some(Finish::Aborted) => {
            return Err(StudioError::status(499, "Text model request aborted"))
        }
        Some(Finish::Error(message)) => {
            let message = if message.is_empty() {
                "Text model request error".to_string()
            } else {
                message.clone()
            };
            return Err(StudioError::status(502, message));
        }
        _ if cancel.is_cancelled() => {
            return Err(StudioError::status(499, "Text model request aborted"))
        }
        _ => {}
    }

    let mut output: Vec<Value> = Vec::new();
    if !reasoning.trim().is_empty() {
        output.push(json!({
            "id": new_id("rs"),
            "type": "reasoning",
            "summary": [],
            "encrypted_content": encode_reasoning(&reasoning),
        }));
    }
    if !text.trim().is_empty() {
        output.push(json!({
            "id": new_id("msg"),
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{ "type": "output_text", "text": text, "annotations": [] }],
        }));
    }
    for call in tool_calls.into_iter().filter(|call| !call.name.is_empty()) {
        output.push(json!({
            "id": new_id("fc"),
            "type": "function_call",
            "status": "completed",
            "call_id": call.id,
            "name": call.name,
            "arguments": call.arguments,
        }));
    }
    if output.is_empty() && finish == Some(Finish::MaxTokens) {
        return Err(StudioError::status(
            502,
            "The text model ran out of output tokens before answering",
        ));
    }

    let mut response = Map::new();
    response.insert("id".into(), Value::String(new_id("resp")));
    response.insert("object".into(), "response".into());
    response.insert("created_at".into(), json!(unix_seconds()));
    response.insert("status".into(), "completed".into());
    response.insert(
        "model".into(),
        Value::String(format!("{}/{}", route.provider, route.model)),
    );
    response.insert("output".into(), Value::Array(output));
    Ok(Value::Object(response))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;
    use std::sync::Mutex;
    use studio_core::llm::{LlmStream, ModelRoute};

    /// A fake [`Llm`] that records requests and replays scripted events.
    struct FakeLlm {
        route: Option<ModelRoute>,
        events: Vec<LlmEvent>,
        seen: Mutex<Vec<ChatRequest>>,
    }

    impl FakeLlm {
        fn new(events: Vec<LlmEvent>) -> Self {
            Self {
                route: Some(ModelRoute {
                    provider: "deepseek".into(),
                    model: "deepseek-test".into(),
                }),
                events,
                seen: Mutex::new(Vec::new()),
            }
        }

        fn last(&self) -> ChatRequest {
            self.seen
                .lock()
                .expect("lock")
                .last()
                .cloned()
                .expect("a request")
        }
    }

    #[async_trait::async_trait]
    impl Llm for FakeLlm {
        async fn route(&self) -> Option<ModelRoute> {
            self.route.clone()
        }

        async fn stream(
            &self,
            request: ChatRequest,
            _cancel: CancellationToken,
        ) -> StudioResult<LlmStream> {
            self.seen.lock().expect("lock").push(request);
            Ok(stream::iter(self.events.clone()).boxed())
        }
    }

    fn gen_args() -> String {
        json!({ "id": "cover", "prompt": "a lighthouse at dusk" }).to_string()
    }

    fn tools() -> Value {
        json!([
            { "type": "function", "name": "generate_image", "description": "make one image",
              "parameters": { "type": "object", "properties": { "id": { "type": "string" }, "prompt": { "type": "string" } } }, "strict": true },
            { "type": "web_search" }
        ])
    }

    #[test]
    fn reasoning_round_trips_and_rejects_foreign_values() {
        let encoded = encode_reasoning("hmm, ünïcode");
        assert!(encoded.starts_with("dsh-reasoning:"));
        assert_eq!(decode_reasoning(&Value::String(encoded)), "hmm, ünïcode");
        assert_eq!(decode_reasoning(&json!("gAAAA-opaque-openai-blob")), "");
        assert_eq!(decode_reasoning(&json!(42)), "");
        assert_eq!(decode_reasoning(&Value::Null), "");
        // Node-style leniency: missing padding still decodes.
        assert_eq!(decode_reasoning(&json!("dsh-reasoning:aG1t")), "hmm");
        assert_eq!(decode_reasoning(&json!("dsh-reasoning:aGk")), "hi");
    }

    #[test]
    fn conversion_drops_empty_assistant_turns() {
        let request = responses_to_chat(&json!({
            "input": [{ "role": "assistant", "content": [{ "type": "output_text", "text": "  " }] }, { "role": "user", "content": "hi" }]
        }));
        assert_eq!(request.messages.len(), 1);
    }

    #[test]
    fn conversion_maps_instructions_images_and_tools() {
        let request = responses_to_chat(&json!({
            "model": "x",
            "instructions": "You are an image agent.",
            "input": [
                { "role": "developer", "content": "Be brief." },
                { "role": "user", "content": [
                    { "type": "input_text", "text": "draw a lighthouse" },
                    { "type": "input_image", "image_url": "data:image/png;base64,AAAA" }
                ] }
            ],
            "tools": tools(),
        }));
        assert_eq!(
            request.system.as_deref(),
            Some("You are an image agent.\n\nBe brief.")
        );
        let ChatMessage::User { content } = &request.messages[0] else {
            panic!("user first")
        };
        let ContentPart::Text(text) = &content[0] else {
            panic!("text part")
        };
        assert!(text.contains(IMAGE_PLACEHOLDER) && text.contains("draw a lighthouse"));
        assert_eq!(request.tools.len(), 1);
        assert_eq!(request.tools[0].name, "generate_image");
        assert_eq!(request.tools[0].parameters["type"], "object");
    }

    #[test]
    fn plain_string_input_is_one_user_message() {
        let request = responses_to_chat(&json!({ "input": "hi" }));
        assert_eq!(request.messages, vec![ChatMessage::user_text("hi")]);
        assert_eq!(request.system, None);
        assert!(responses_to_chat(&json!({})).messages.is_empty());
    }

    #[test]
    fn tool_outputs_follow_the_plugin_rules() {
        let request = responses_to_chat(&json!({ "input": [
            { "type": "function_call", "call_id": 7, "name": "f", "arguments": { "a": 1 } },
            { "type": "function_call_output", "call_id": 7, "output": "" },
            { "type": "function_call_output", "call_id": "c2", "output": [{ "type": "input_text", "text": "listed" }] },
            { "type": "function_call_output", "call_id": "c3", "output": { "ok": true } },
            { "type": "function_call_output", "call_id": "c4" },
            { "type": "function_call_output", "output": "orphan" },
            { "type": "function_call", "name": "no_id" },
            { "type": "function_call", "call_id": 8.0, "name": "g", "arguments": null },
            { "type": "function_call_output", "call_id": 8.0, "output": "eight" },
            { "type": "web_search_call", "id": "ws" }
        ] }));
        assert_eq!(
            request.messages,
            vec![
                ChatMessage::Assistant {
                    text: String::new(),
                    reasoning: None,
                    tool_calls: vec![ToolCall {
                        id: "7".into(),
                        name: "f".into(),
                        arguments: "{\"a\":1}".into()
                    }],
                },
                ChatMessage::Tool {
                    call_id: "7".into(),
                    content: "(empty)".into()
                },
                ChatMessage::Tool {
                    call_id: "c2".into(),
                    content: "listed".into()
                },
                ChatMessage::Tool {
                    call_id: "c3".into(),
                    content: "{\"ok\":true}".into()
                },
                ChatMessage::Tool {
                    call_id: "c4".into(),
                    content: "\"\"".into()
                },
                ChatMessage::Assistant {
                    text: String::new(),
                    reasoning: None,
                    tool_calls: vec![ToolCall {
                        id: "8".into(),
                        name: "g".into(),
                        arguments: "{}".into()
                    }],
                },
                ChatMessage::Tool {
                    call_id: "8".into(),
                    content: "eight".into()
                },
            ]
        );
    }

    #[tokio::test]
    async fn agent_round_trip_matches_the_plugin() {
        let llm = FakeLlm::new(vec![
            LlmEvent::ReasoningDelta("hm".into()),
            LlmEvent::ReasoningDelta("m".into()),
            LlmEvent::TextDelta("Making ".into()),
            LlmEvent::TextDelta("it now.".into()),
            LlmEvent::ToolCall(ToolCall {
                id: "call_1".into(),
                name: "generate_image".into(),
                arguments: gen_args(),
            }),
            LlmEvent::Finish(Finish::ToolCalls),
        ]);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let first = run_responses(
            &llm,
            &json!({
                "model": "x",
                "instructions": "You are an image agent.",
                "input": [{ "role": "user", "content": [{ "type": "input_text", "text": "draw a lighthouse" }] }],
                "tools": tools(),
            }),
            CancellationToken::new(),
            Some(sender),
        )
        .await
        .expect("first turn");
        assert_eq!(receiver.recv().await.as_deref(), Some("Making "));
        assert_eq!(receiver.recv().await.as_deref(), Some("it now."));

        assert_eq!(first["object"], "response");
        assert_eq!(first["status"], "completed");
        assert_eq!(first["model"], "deepseek/deepseek-test");
        assert!(first["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("resp_")));
        let output = first["output"].as_array().expect("output");
        assert_eq!(output.len(), 3);
        assert!(output[0]["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("rs_")));
        assert_eq!(decode_reasoning(&output[0]["encrypted_content"]), "hmm");
        assert!(output[1]["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("msg_")));
        assert_eq!(output[1]["content"][0]["text"], "Making it now.");
        assert!(output[2]["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("fc_")));
        assert_eq!(output[2]["call_id"], "call_1");
        assert_eq!(output[2]["name"], "generate_image");
        assert_eq!(output[2]["arguments"], gen_args());

        // Replay the turn the way the app does.
        let mut input = vec![
            json!({ "role": "user", "content": [{ "type": "input_text", "text": "draw a lighthouse" }] }),
        ];
        input.extend(output.iter().cloned());
        input.push(json!({ "type": "function_call_output", "call_id": "call_1", "output": "{\"status\":\"completed\"}" }));
        input.push(json!({ "role": "user", "content": [
            { "type": "input_image", "image_url": "data:image/png;base64,AAAA" },
            { "type": "input_text", "text": "<ref id=\"round-1-image-1\" />" }
        ] }));
        run_responses(
            &llm,
            &json!({ "instructions": "You are an image agent.", "input": input, "tools": tools() }),
            CancellationToken::new(),
            None,
        )
        .await
        .expect("second turn");
        let replay = llm.last().messages;
        assert_eq!(replay.len(), 4, "user, assistant, tool, user");
        assert!(matches!(replay[0], ChatMessage::User { .. }));
        let ChatMessage::Assistant {
            text,
            reasoning,
            tool_calls,
        } = &replay[1]
        else {
            panic!("assistant second")
        };
        assert_eq!(text, "Making it now.");
        assert_eq!(reasoning.as_deref(), Some("hmm"));
        assert_eq!(
            tool_calls[0],
            ToolCall {
                id: "call_1".into(),
                name: "generate_image".into(),
                arguments: gen_args()
            }
        );
        let ChatMessage::Tool { call_id, content } = &replay[2] else {
            panic!("tool third")
        };
        assert_eq!(call_id, "call_1");
        assert!(content.contains("completed"));
        assert!(matches!(replay[3], ChatMessage::User { .. }));
    }

    #[tokio::test]
    async fn errors_map_to_plugin_statuses() {
        let body = json!({ "input": "hi" });
        let cancel = CancellationToken::new;

        let mut unconfigured = FakeLlm::new(vec![]);
        unconfigured.route = None;
        let error = run_responses(&unconfigured, &body, cancel(), None)
            .await
            .expect_err("503");
        assert_eq!(
            (error.status, error.message.as_str()),
            (Some(503), NOT_CONFIGURED)
        );

        let error = run_responses(
            &FakeLlm::new(vec![]),
            &json!({ "input": [] }),
            cancel(),
            None,
        )
        .await
        .expect_err("400");
        assert_eq!(
            (error.status, error.message.as_str()),
            (Some(400), "Request has no messages")
        );

        let failing = FakeLlm::new(vec![LlmEvent::Finish(Finish::Error(
            "insufficient balance".into(),
        ))]);
        let error = run_responses(&failing, &body, cancel(), None)
            .await
            .expect_err("502");
        assert_eq!(
            (error.status, error.message.as_str()),
            (Some(502), "insufficient balance")
        );

        let aborted = FakeLlm::new(vec![
            LlmEvent::TextDelta("x".into()),
            LlmEvent::Finish(Finish::Aborted),
        ]);
        assert_eq!(
            run_responses(&aborted, &body, cancel(), None)
                .await
                .expect_err("499")
                .status,
            Some(499)
        );

        let starved = FakeLlm::new(vec![
            LlmEvent::ReasoningDelta("  ".into()),
            LlmEvent::Finish(Finish::MaxTokens),
        ]);
        let error = run_responses(&starved, &body, cancel(), None)
            .await
            .expect_err("max tokens");
        assert_eq!(error.status, Some(502));
        assert_eq!(
            error.message,
            "The text model ran out of output tokens before answering"
        );

        // Max tokens after some text is still an answer.
        let partial = FakeLlm::new(vec![
            LlmEvent::TextDelta("half".into()),
            LlmEvent::Finish(Finish::MaxTokens),
        ]);
        let response = run_responses(&partial, &body, cancel(), None)
            .await
            .expect("partial answer");
        assert_eq!(response["output"][0]["content"][0]["text"], "half");
    }
}
