//! Shared server state.

use crate::security::LaunchTokens;
use crate::store::Store;
use futures::future::{BoxFuture, Shared};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use studio_core::llm::Llm;
use studio_core::{CancellationToken, Paths, Settings, SettingsStore, StudioResult};
use tokio::sync::{Mutex, Semaphore};

/// A running upscaler install that concurrent requests await together.
pub type InstallFuture = Shared<BoxFuture<'static, StudioResult<Value>>>;

pub struct AppState {
    pub paths: Paths,
    pub settings: SettingsStore,
    pub store: Store,
    /// Client for outgoing requests to fixed or user-chosen addresses (text
    /// model, upscaler install, profile test).
    pub http: reqwest::Client,
    /// Client for the user's image API (proxy, generations, edits): follows
    /// redirects only within the same host (`outbound::api_client`).
    pub api_http: reqwest::Client,
    /// At most `Settings::codex_concurrency()` codex processes at once.
    pub codex_limit: Arc<Semaphore>,
    /// One upscale at a time (the GPU is the bottleneck).
    pub upscale_limit: Arc<Semaphore>,
    /// The upscaler install in progress, if any (single flight).
    pub upscaler_install: Mutex<Option<InstallFuture>>,
    /// Serialises reads and writes of `spending.json` (and orders overlapping balance readings).
    pub spending: Mutex<crate::spending::Recorder>,
    pub llm: Arc<dyn Llm>,
    pub launch: Arc<LaunchTokens>,
    /// Value of the `studio_session` cookie.
    pub session_secret: String,
    pub version: String,
    /// The real bound port (used by the Host check).
    pub port: u16,
    pub require_session: bool,
    /// Cancelled when the server stops; request tokens are its children.
    pub shutdown: CancellationToken,
}

pub type SharedState = Arc<AppState>;

impl AppState {
    /// `backupDir()`: the configured absolute folder, else the default.
    pub fn backup_dir(&self, settings: &Settings) -> PathBuf {
        Settings::absolute(&settings.backup_dir).unwrap_or_else(|| self.paths.default_backup_dir.clone())
    }

    /// `codexOptions()`: the codex binary (resolved on every call, like the plugin) and `CODEX_HOME`.
    pub async fn codex_options(&self) -> studio_codex::CodexOptions {
        let settings = self.settings.get().await;
        let configured_bin = Some(settings.codex_bin.trim()).filter(|s| !s.is_empty());
        let configured_home = Some(settings.codex_home.trim()).filter(|s| !s.is_empty());
        studio_codex::CodexOptions {
            bin: studio_codex::resolve_bin(configured_bin).await,
            codex_home: studio_codex::codex_home(configured_home),
        }
    }
}

/// `codexHomeOf(override)`: the configured folder, else `$CODEX_HOME`, else `~/.codex`.
pub fn effective_codex_home(configured: &str) -> PathBuf {
    studio_codex::codex_home(Some(configured.trim()).filter(|s| !s.is_empty()))
}
