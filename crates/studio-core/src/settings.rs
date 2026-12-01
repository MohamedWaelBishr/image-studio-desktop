//! The settings file (`<data_dir>/settings.json`).
//!
//! It merges what the Node plugin split between the host config (`config.*`)
//! and its own `settings.json`. Field names are camelCase on disk. Unknown keys
//! are kept, so an older app never drops a newer app's settings.

use crate::error::{StudioError, StudioResult};
use crate::util::write_json_atomic;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    /// Real API address behind `/proxy` (e.g. `https://api.openai.com/v1`).
    pub proxy_target: String,
    /// Absolute path to the `codex` binary; empty means auto-detect.
    pub codex_bin: String,
    /// `CODEX_HOME` override; empty means `$CODEX_HOME` or `~/.codex`.
    pub codex_home: String,
    /// Per-install bearer token for the Codex and text-model bridges.
    pub codex_token: String,
    /// Codex processes allowed at once; 0 means the default (2).
    pub codex_concurrency: u32,
    /// Absolute backup folder; empty means `Paths::default_backup_dir`.
    pub backup_dir: String,
    /// Backups to keep (a multi-part backup counts once); 0 means the default (10).
    pub backup_keep: u32,
    /// Absolute path to a Real-ESRGAN binary; empty means the managed install.
    pub upscaler_bin: String,
    /// Absolute models folder for `upscaler_bin`; empty means `<bin dir>/models`.
    pub upscaler_models: String,
    /// The text model that replaces the DeepSeek Harness model.
    pub llm: LlmSettings,
    /// Keys this version does not know; written back unchanged.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// An OpenAI-compatible Chat Completions endpoint used for prompt tools,
/// Slides / Campaign / Worksheet planning and Agent chat.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct LlmSettings {
    /// `deepseek`, `openai`, `openrouter` or `custom`; only used by the settings UI.
    pub preset: String,
    /// Display name of the provider (shown where the plugin showed the DSH provider).
    pub provider: String,
    /// Base URL, e.g. `https://api.deepseek.com/v1`.
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// Reasoning-effort ids the model accepts, least to most (e.g. `["low","medium","high"]`).
    /// Empty means the model takes no effort parameter.
    pub reasoning_efforts: Vec<String>,
    /// Extra HTTP headers sent with every request (e.g. OpenRouter's `HTTP-Referer`).
    pub headers: Map<String, Value>,
}

impl LlmSettings {
    /// True when a request can be attempted.
    pub fn is_configured(&self) -> bool {
        !self.base_url.trim().is_empty() && !self.model.trim().is_empty()
    }
}

impl Settings {
    pub fn codex_concurrency(&self) -> usize {
        if self.codex_concurrency == 0 { 2 } else { self.codex_concurrency.min(8) as usize }
    }

    pub fn backup_keep(&self) -> usize {
        if self.backup_keep == 0 { 10 } else { self.backup_keep.clamp(1, 100) as usize }
    }

    /// `Some(path)` when `value` is a non-empty absolute path.
    pub fn absolute(value: &str) -> Option<PathBuf> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return None;
        }
        let path = PathBuf::from(trimmed);
        path.is_absolute().then_some(path)
    }
}

/// Shared, persisted settings. Cheap to clone.
#[derive(Debug, Clone)]
pub struct SettingsStore {
    file: Arc<PathBuf>,
    inner: Arc<RwLock<Settings>>,
    /// Serializes writes so two updates never interleave on disk.
    write_lock: Arc<tokio::sync::Mutex<()>>,
}

impl SettingsStore {
    /// Load `file`; a missing or unreadable file gives defaults.
    pub async fn load(file: impl AsRef<Path>) -> Self {
        let file = file.as_ref().to_path_buf();
        let settings = match tokio::fs::read(&file).await {
            Ok(bytes) => serde_json::from_slice::<Settings>(&bytes).unwrap_or_else(|error| {
                tracing::warn!("settings file {} is not valid JSON ({error}); using defaults", file.display());
                Settings::default()
            }),
            Err(_) => Settings::default(),
        };
        Self::with_settings(file, settings)
    }

    /// A store that starts from `settings` (tests, harness).
    pub fn with_settings(file: impl Into<PathBuf>, settings: Settings) -> Self {
        Self {
            file: Arc::new(file.into()),
            inner: Arc::new(RwLock::new(settings)),
            write_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    /// A snapshot of the current settings.
    pub async fn get(&self) -> Settings {
        self.inner.read().await.clone()
    }

    /// Apply `change`, persist, and return the new settings.
    pub async fn update<F>(&self, change: F) -> StudioResult<Settings>
    where
        F: FnOnce(&mut Settings),
    {
        let _guard = self.write_lock.lock().await;
        let next = {
            let mut settings = self.inner.write().await;
            change(&mut settings);
            settings.clone()
        };
        write_json_atomic(&self.file, &serde_json::to_value(&next).map_err(StudioError::from)?).await?;
        restrict_permissions(&self.file).await;
        Ok(next)
    }

    /// The per-install bridge token, created (and saved) on first use.
    pub async fn codex_token(&self) -> StudioResult<String> {
        {
            let settings = self.inner.read().await;
            if settings.codex_token.len() >= 32 {
                return Ok(settings.codex_token.clone());
            }
        }
        let token = format!("gipg-codex-{}", crate::util::random_hex(24));
        let saved = self
            .update(|settings| {
                if settings.codex_token.len() < 32 {
                    settings.codex_token = token.clone();
                }
            })
            .await?;
        Ok(saved.codex_token)
    }
}

/// The file holds API keys: keep it readable by the user only (Unix).
async fn restrict_permissions(file: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600)).await;
    }
    #[cfg(not(unix))]
    {
        let _ = file;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn round_trip_keeps_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        tokio::fs::write(&file, r#"{"proxyTarget":"https://x/v1","futureKey":{"a":1}}"#).await.unwrap();
        let store = SettingsStore::load(&file).await;
        assert_eq!(store.get().await.proxy_target, "https://x/v1");
        store.update(|s| s.codex_bin = "/usr/local/bin/codex".into()).await.unwrap();
        let raw: Value = serde_json::from_slice(&tokio::fs::read(&file).await.unwrap()).unwrap();
        assert_eq!(raw["futureKey"]["a"], 1);
        assert_eq!(raw["codexBin"], "/usr/local/bin/codex");
    }

    #[tokio::test]
    async fn token_is_created_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::load(dir.path().join("s.json")).await;
        let a = store.codex_token().await.unwrap();
        let b = store.codex_token().await.unwrap();
        assert_eq!(a, b);
        assert!(a.starts_with("gipg-codex-") && a.len() >= 32);
    }
}
