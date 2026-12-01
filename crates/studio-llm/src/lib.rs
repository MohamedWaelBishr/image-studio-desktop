//! Text model for Image Studio: an OpenAI-compatible Chat Completions client
//! (DeepSeek, OpenAI, OpenRouter, or any compatible server) implementing
//! [`studio_core::llm::Llm`], plus the Responses API bridge Agent chat uses.

pub mod client;
pub mod responses;

pub use client::{test_connection, OpenAiCompatLlm};
