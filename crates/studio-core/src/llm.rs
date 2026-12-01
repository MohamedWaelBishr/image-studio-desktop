//! The text-model interface.
//!
//! In DeepSeek Harness the plugin borrowed the host's `llm` service and the
//! user's selected model. Standalone, `studio-llm` implements [`Llm`] over any
//! OpenAI-compatible Chat Completions endpoint configured in settings. Prompt
//! tools (`studio-assist`) and the Agent chat bridge depend only on this trait,
//! so they can be tested with a fake.

use crate::error::StudioResult;
use futures::stream::BoxStream;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// Which provider and model answered (shown in the app, e.g. "deepseek / deepseek-chat").
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelRoute {
    pub provider: String,
    pub model: String,
}

/// How much reasoning to ask for. `Least`/`Most` pick the first/last entry of
/// `LlmSettings::reasoning_efforts`; with no efforts configured, nothing is sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Reasoning {
    #[default]
    Default,
    Least,
    Most,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ContentPart {
    Text(String),
    /// `data:` or `https:` image URL (only sent to models that accept images).
    ImageUrl(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// JSON-encoded arguments, exactly as the model produced them.
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ChatMessage {
    User { content: Vec<ContentPart> },
    Assistant { text: String, reasoning: Option<String>, tool_calls: Vec<ToolCall> },
    Tool { call_id: String, content: String },
}

impl ChatMessage {
    pub fn user_text(text: impl Into<String>) -> Self {
        Self::User { content: vec![ContentPart::Text(text.into())] }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments.
    pub parameters: Value,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChatRequest {
    pub system: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub max_tokens: Option<u32>,
    pub reasoning: Reasoning,
    pub tools: Vec<ToolSpec>,
}

/// Why the model stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finish {
    Stop,
    /// Ran out of output tokens (`finish_reason: "length"`).
    MaxTokens,
    ToolCalls,
    Error(String),
    Aborted,
}

/// One streamed event. Tool calls arrive complete (the client assembles deltas).
#[derive(Debug, Clone, PartialEq)]
pub enum LlmEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCall(ToolCall),
    /// Always the last event of a stream.
    Finish(Finish),
}

pub type LlmStream = BoxStream<'static, LlmEvent>;

#[async_trait::async_trait]
pub trait Llm: Send + Sync {
    /// The configured provider and model, or `None` when no text model is set up.
    async fn route(&self) -> Option<ModelRoute>;

    /// Start one streamed completion. Errors before the stream starts (no model
    /// configured, HTTP failure, bad status) are returned here with a status:
    /// 503 when nothing is configured, 401/4xx/5xx passed through from the
    /// provider when meaningful, otherwise 502. Errors after it starts arrive as
    /// `Finish::Error`. Cancelling `cancel` ends the stream with `Finish::Aborted`.
    async fn stream(&self, request: ChatRequest, cancel: CancellationToken) -> StudioResult<LlmStream>;
}

/// Message shown when no text model is configured (replaces "only inside DeepSeek Harness").
pub const NOT_CONFIGURED: &str = "No text model is set up yet: open your avatar menu (top right) → Settings… → Text model, and add a provider and API key";
