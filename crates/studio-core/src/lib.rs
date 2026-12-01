//! Shared building blocks for the Image Studio desktop app.
//!
//! Every other crate depends on this one and only this one for cross-cutting
//! types, so the subsystem crates can be built and tested independently:
//!
//! - [`StudioError`]: the error every subsystem returns (an optional HTTP status
//!   plus a message the app shows the user).
//! - [`settings`]: the persisted settings file and its store.
//! - [`paths`]: where the app keeps its data on macOS and Windows.
//! - [`llm`]: the text-model interface (replaces the DeepSeek Harness `llm` service).
//! - [`util`]: small helpers shared by several crates (atomic JSON writes, image sniffing).

pub mod error;
pub mod llm;
pub mod paths;
pub mod process;
pub mod settings;
pub mod util;

pub use error::{StudioError, StudioResult};
pub use paths::Paths;
pub use settings::{LlmSettings, Settings, SettingsStore};
pub use tokio_util::sync::CancellationToken;

/// Path prefixes the vendored app calls. They are kept byte-for-byte from the
/// DeepSeek Harness plugin so the same frontend build runs in both hosts.
pub mod routes {
    pub const BASE: &str = "/plugins/dsh-gpt-image-playground";
    pub const API: &str = "/plugins/dsh-gpt-image-playground/api";
    pub const APP: &str = "/plugins/dsh-gpt-image-playground/app";
    pub const PROXY: &str = "/plugins/dsh-gpt-image-playground/proxy";
    pub const SETTINGS: &str = "/plugins/dsh-gpt-image-playground/settings";
    /// OpenAI Images API look-alike backed by `codex exec`.
    pub const CODEX: &str = "/plugins/dsh-gpt-image-playground/codex";
    /// OpenAI Responses API look-alike backed by the configured text model (Agent chat).
    pub const CHAT: &str = "/plugins/dsh-gpt-image-playground/dsh-llm";
}
