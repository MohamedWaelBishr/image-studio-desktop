//! Golden tests: replay the cases recorded from the plugin's own `runAssist`
//! (`scripts/golden/assist.mjs`) through `run_assist` with a fake text model,
//! and require the same system prompt, user message, token budget, reasoning
//! effort, and the same result or error.

use futures::stream::{self, StreamExt};
use serde_json::Value;
use std::sync::Mutex;
use studio_assist::{action_names, build_prompts, run_assist, AssistRequest};
use studio_core::llm::{ChatMessage, ChatRequest, ContentPart, Finish, Llm, LlmEvent, LlmStream, ModelRoute, Reasoning, NOT_CONFIGURED};
use studio_core::{CancellationToken, StudioResult};

/// Answers with a scripted text in small chunks, then a finish reason; records each request.
struct FakeLlm {
    route: Option<ModelRoute>,
    answer: String,
    finish: Finish,
    seen: Mutex<Vec<ChatRequest>>,
}

impl FakeLlm {
    fn new(answer: &str, finish: Finish) -> Self {
        let route = ModelRoute { provider: "test-provider".into(), model: "test-model".into() };
        Self { route: Some(route), answer: answer.into(), finish, seen: Mutex::new(Vec::new()) }
    }
}

#[async_trait::async_trait]
impl Llm for FakeLlm {
    async fn route(&self) -> Option<ModelRoute> {
        self.route.clone()
    }

    async fn stream(&self, request: ChatRequest, _cancel: CancellationToken) -> StudioResult<LlmStream> {
        self.seen.lock().expect("lock").push(request);
        let chars: Vec<char> = self.answer.chars().collect();
        let mut events: Vec<LlmEvent> = vec![LlmEvent::ReasoningDelta("thinking".into())];
        events.extend(chars.chunks(9).map(|chunk| LlmEvent::TextDelta(chunk.iter().collect())));
        events.push(LlmEvent::Finish(self.finish.clone()));
        Ok(stream::iter(events).boxed())
    }
}

fn load(file: &str) -> Vec<Value> {
    let path = format!("{}/tests/fixtures/{file}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"))
}

fn finish_of(case: &Value) -> Finish {
    match case["finish"].as_str() {
        Some("max-tokens") => Finish::MaxTokens,
        Some("error") => Finish::Error("upstream exploded (500)".into()),
        Some("aborted") => Finish::Aborted,
        _ => Finish::Stop,
    }
}

fn reasoning_name(reasoning: Reasoning) -> &'static str {
    match reasoning {
        Reasoning::Least => "least",
        Reasoning::Most => "most",
        Reasoning::Default => "default",
    }
}

fn user_text(request: &ChatRequest) -> String {
    match request.messages.as_slice() {
        [ChatMessage::User { content }] => match content.as_slice() {
            [ContentPart::Text(text)] => text.clone(),
            other => panic!("unexpected content {other:?}"),
        },
        other => panic!("unexpected messages {other:?}"),
    }
}

/// `JSON.stringify` writes a lone surrogate (an emoji the plugin's `.slice()` cut
/// in half) as a `\udXXX` escape; the port has U+FFFD there instead (a Rust
/// string cannot hold half a character). Only deck_translate's JSON listing in
/// the user message can show this. Rewrites such escapes in the expected text.
fn lone_surrogate_escapes_to_fffd(text: &str) -> String {
    // `\uXXXX` at the start of `s`, as a number.
    let escape = |s: &str| s.strip_prefix("\\u").and_then(|rest| rest.get(..4)).and_then(|hex| u32::from_str_radix(hex, 16).ok());
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("\\u") {
        let (head, tail) = rest.split_at(at);
        out.push_str(head);
        // An odd run of backslashes before it means this backslash is itself escaped.
        let escaped = out.chars().rev().take_while(|c| *c == '\\').count() % 2 == 1;
        let code = escape(tail);
        let paired = code.is_some_and(|c| (0xD800..0xDC00).contains(&c)) && escape(&tail[6..]).is_some_and(|c| (0xDC00..0xE000).contains(&c));
        match code {
            Some(0xD800..=0xDFFF) if !escaped && !paired => {
                out.push('\u{FFFD}');
                rest = &tail[6..];
            }
            _ => {
                out.push_str(&tail[..2]);
                rest = &tail[2..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Run every case of a fixture file; collect differences instead of stopping at the first.
async fn replay(file: &str) -> usize {
    let cases = load(file);
    let mut failures = Vec::new();
    for case in &cases {
        let name = case["name"].as_str().unwrap_or("?");
        let llm = FakeLlm::new(case["answer"].as_str().unwrap_or(""), finish_of(case));
        let outcome = run_assist(&llm, AssistRequest::from_body(&case["body"]), CancellationToken::new()).await;
        let seen = llm.seen.lock().expect("lock").clone();

        match (&case["request"], seen.first()) {
            (Value::Null, None) => {}
            (Value::Null, Some(_)) => failures.push(format!("{name}: called the model, the plugin did not")),
            (_, None) => failures.push(format!("{name}: did not call the model")),
            (expected, Some(request)) => {
                // A fixture may leave the system prompt out (fuzz-parsers.json).
                if expected.get("system").is_some() && expected["system"].as_str() != request.system.as_deref() {
                    failures.push(format!(
                        "{name}: system differs\n--- expected\n{}\n--- actual\n{}",
                        expected["system"].as_str().unwrap_or(""),
                        request.system.as_deref().unwrap_or("")
                    ));
                }
                let user = user_text(request);
                if expected["user"].as_str().map(lone_surrogate_escapes_to_fffd).as_deref() != Some(user.as_str()) {
                    failures.push(format!("{name}: user differs\n--- expected\n{}\n--- actual\n{user}", expected["user"].as_str().unwrap_or("")));
                }
                if expected["maxTokens"].as_u64() != request.max_tokens.map(u64::from) {
                    failures.push(format!("{name}: maxTokens {} vs {:?}", expected["maxTokens"], request.max_tokens));
                }
                if expected["reasoning"].as_str() != Some(reasoning_name(request.reasoning)) {
                    failures.push(format!("{name}: reasoning {} vs {:?}", expected["reasoning"], request.reasoning));
                }
                if request.messages.len() != 1 || !request.tools.is_empty() {
                    failures.push(format!("{name}: expected one user message and no tools"));
                }
            }
        }

        match (outcome, case.get("result"), case.get("error")) {
            (Ok(actual), Some(expected), _) => {
                // Serialized comparison: key order counts.
                let (a, e) = (serde_json::to_string(&actual).unwrap_or_default(), serde_json::to_string(expected).unwrap_or_default());
                if a != e {
                    failures.push(format!("{name}: result differs\n  expected: {e}\n  actual:   {a}"));
                }
            }
            (Err(error), None, Some(expected)) => {
                let message = expected["message"].as_str().unwrap_or("").replace("DeepSeek", "The text model");
                if error.message != message || error.status.map(u64::from) != expected["status"].as_u64() {
                    failures.push(format!("{name}: error {:?} {:?}, expected {} {message:?}", error.status, error.message, expected["status"]));
                }
            }
            (Ok(actual), _, expected) => failures.push(format!("{name}: succeeded with {actual}, expected error {expected:?}")),
            (Err(error), expected, _) => failures.push(format!("{name}: failed with {error:?}, expected {expected:?}")),
        }
    }
    assert!(failures.is_empty(), "{file}: {} of {} cases differ:\n\n{}", failures.len(), cases.len(), failures.join("\n\n"));
    cases.len()
}

#[tokio::test]
async fn prompts_match_the_plugin() {
    assert!(replay("prompts.json").await > 50);
}

#[tokio::test]
async fn parsers_match_the_plugin() {
    assert!(replay("parsers.json").await > 100);
}

/// Seeded random inputs and answers (Unicode cuts, JS whitespace, odd numbers, broken JSON).
#[tokio::test]
async fn fuzzed_prompts_match_the_plugin() {
    assert!(replay("fuzz-prompts.json").await >= 27 * 4);
}

#[tokio::test]
async fn fuzzed_parsers_match_the_plugin() {
    assert!(replay("fuzz-parsers.json").await >= 27 * 16);
}

#[test]
fn every_plugin_action_is_ported() {
    let expected: Vec<String> = load("actions.json").iter().filter_map(|a| a.as_str().map(String::from)).collect();
    let actual: Vec<String> = action_names().map(String::from).collect();
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 27);
}

#[tokio::test]
async fn no_text_model_is_503() {
    let mut llm = FakeLlm::new("x", Finish::Stop);
    llm.route = None;
    let request = AssistRequest { action: "translate".into(), prompt: "hola".into(), ..Default::default() };
    let error = run_assist(&llm, request, CancellationToken::new()).await.expect_err("no route");
    assert_eq!(error.status, Some(503));
    assert_eq!(error.message, NOT_CONFIGURED);
    assert!(llm.seen.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn request_checks_come_before_the_route_check() {
    let mut llm = FakeLlm::new("x", Finish::Stop);
    llm.route = None;
    let request = AssistRequest { action: "nope".into(), ..Default::default() };
    let error = run_assist(&llm, request, CancellationToken::new()).await.expect_err("unknown");
    assert_eq!((error.status, error.message.as_str()), (Some(400), "unknown action \"nope\""));
}

#[tokio::test]
async fn cancelled_before_answer_is_499() {
    let llm = FakeLlm::new("A long enough answer", Finish::Aborted);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let request = AssistRequest { action: "translate".into(), prompt: "hola".into(), ..Default::default() };
    let error = run_assist(&llm, request, cancel).await.expect_err("cancelled");
    assert!(error.is_cancelled());
}

#[test]
fn build_prompts_matches_run_assist_inputs() {
    let request = AssistRequest { action: "slide_steps".into(), ..Default::default() };
    let prompts = build_prompts(request).expect("prompts");
    assert_eq!(prompts.max_tokens, 4000);
    assert_eq!(prompts.reasoning, Reasoning::Most);
    assert!(prompts.user.starts_with("Deck: \n\nSlides:\n"));
}

#[test]
fn from_body_mirrors_the_route() {
    let body = serde_json::json!({ "action": 5, "prompt": 3, "error": "e", "complaint": null, "frames": "0", "options": [1] });
    let request = AssistRequest::from_body(&body);
    assert_eq!(request.action, "5");
    assert_eq!(request.prompt, "");
    assert_eq!(request.error.as_deref(), Some("e"));
    assert_eq!(request.complaint, None);
    assert_eq!(request.frames, None);
    assert_eq!(request.options, Some(serde_json::json!([1])));
}
