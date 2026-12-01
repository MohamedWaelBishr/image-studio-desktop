//! Profiles, generation history and content-addressed images (port of the
//! `Store` class, index.js:322-474). Records are kept as JSON objects so keys
//! this version does not know survive a rewrite.

use crate::js;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::LazyLock;
use studio_core::util::{extension_for, read_json_or, sniff_image_mime, write_json_atomic};
use studio_core::{Paths, StudioResult};
use tokio::sync::Mutex;

/// `DEFAULT_TIMEOUT_MS / 1000`.
pub const DEFAULT_TIMEOUT_SECONDS: f64 = 600.0;

/// Route prefix image URLs are derived from (`ROUTE_PREFIX`).
const IMAGE_ROUTE: &str = "/plugins/dsh-gpt-image-playground/api/image";

/// `new Date().toISOString()`.
pub fn now_iso() -> String {
    let millis = studio_core::util::unix_millis();
    let seconds = (millis / 1000) as i64;
    let (days, secs_of_day) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Civil-from-days (Howard Hinnant), valid for the proleptic Gregorian calendar.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60,
        millis % 1000
    )
}

/// `publicProfile(profile)`: what the app may see (never the key itself).
pub fn public_profile(profile: &Value) -> Value {
    let key = profile.get("apiKey").and_then(Value::as_str).unwrap_or("");
    json!({
        "id": profile.get("id").cloned().unwrap_or(Value::Null),
        "name": profile.get("name").cloned().unwrap_or(Value::Null),
        "provider": or_default(profile, "provider", json!("openai")),
        "baseUrl": profile.get("baseUrl").cloned().unwrap_or(Value::Null),
        "model": profile.get("model").cloned().unwrap_or(Value::Null),
        "models": match profile.get("models") { Some(Value::Array(items)) => Value::Array(items.clone()), _ => json!([]) },
        "apiMode": or_default(profile, "apiMode", json!("images")),
        "quality": or_default(profile, "quality", json!("high")),
        "timeout": or_default(profile, "timeout", js::number_value(DEFAULT_TIMEOUT_SECONDS)),
        "hasKey": !key.is_empty(),
        "keyHint": js::mask_key(key),
    })
}

/// `profile[key] ?? fallback` (`null` and missing both fall back).
fn or_default(profile: &Value, key: &str, fallback: Value) -> Value {
    match profile.get(key) {
        None | Some(Value::Null) => fallback,
        Some(value) => value.clone(),
    }
}

/// `presentTask(task)`: image URLs are derived from the hash, never persisted.
pub fn present_task(task: &Value) -> Value {
    let Value::Object(map) = task else { return task.clone() };
    let images: Vec<Value> = match map.get("images") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|image| {
                let mut image = match image {
                    Value::Object(fields) => fields.clone(),
                    _ => Map::new(),
                };
                if js::truthy(image.get("hash")) {
                    let hash = image.get("hash").map(js::string).unwrap_or_default();
                    let ext = match image.get("ext") {
                        None | Some(Value::Null) => "png".to_string(),
                        Some(ext) => js::string(ext),
                    };
                    image.insert("url".into(), Value::String(format!("{IMAGE_ROUTE}/{hash}.{ext}")));
                }
                Value::Object(image)
            })
            .collect(),
        _ => Vec::new(),
    };
    let mut out = map.clone();
    out.insert("images".into(), Value::Array(images));
    Value::Object(out)
}

/// A stored image: `{ hash, ext, mime, bytes }`.
pub struct StoredImage {
    pub hash: String,
    pub ext: &'static str,
    pub mime: &'static str,
    pub bytes: usize,
}

impl StoredImage {
    pub fn to_json(&self) -> Value {
        json!({ "hash": self.hash, "ext": self.ext, "mime": self.mime, "bytes": self.bytes })
    }
}

static IMAGE_NAME: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[a-f0-9]{64}\.[a-z0-9]{2,4}$").expect("valid regex"));

/// Profiles, tasks and images under the app data directory.
pub struct Store {
    pub profiles_file: PathBuf,
    pub tasks_file: PathBuf,
    pub inbox_file: PathBuf,
    pub image_dir: PathBuf,
    /// Serializes read-modify-write cycles on profiles.json.
    profiles_lock: Mutex<()>,
    /// Serializes read-modify-write cycles on tasks.json.
    tasks_lock: Mutex<()>,
}

impl Store {
    pub fn new(paths: &Paths) -> Self {
        Self {
            profiles_file: paths.profiles_file(),
            tasks_file: paths.tasks_file(),
            inbox_file: paths.inbox_file(),
            image_dir: paths.images_dir(),
            profiles_lock: Mutex::new(()),
            tasks_lock: Mutex::new(()),
        }
    }

    /// `init()`: make the image folder and seed the default profile.
    pub async fn init(&self) -> StudioResult<()> {
        tokio::fs::create_dir_all(&self.image_dir).await?;
        let _guard = self.profiles_lock.lock().await;
        let profiles = read_json_or(&self.profiles_file, json!([])).await?;
        let empty = match profiles.as_array() {
            Some(items) => items.is_empty(),
            None => true,
        };
        if empty {
            write_json_atomic(&self.profiles_file, &json!([seed_profile()])).await?;
        }
        Ok(())
    }

    pub async fn list_profiles(&self) -> StudioResult<Vec<Value>> {
        Ok(match read_json_or(&self.profiles_file, json!([])).await? {
            Value::Array(items) => items,
            _ => Vec::new(),
        })
    }

    /// `saveProfile(input)`: upsert by id; returns the public view.
    pub async fn save_profile(&self, input: &Value) -> StudioResult<Value> {
        let _guard = self.profiles_lock.lock().await;
        let mut profiles = self.list_profiles().await?;
        let id = js::non_empty_str(input.get("id")).map(str::to_string).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let index = profiles.iter().position(|item| item.get("id").and_then(Value::as_str) == Some(id.as_str()));
        let previous = index.map(|i| profiles[i].clone());
        let prev = |key: &str| previous.as_ref().and_then(|p| p.get(key)).filter(|v| !v.is_null()).cloned();

        let mut next = match &previous {
            Some(Value::Object(map)) => map.clone(),
            _ => {
                let mut map = Map::new();
                map.insert("createdAt".into(), Value::String(now_iso()));
                map
            }
        };
        let name = input.get("name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("Untitled profile");
        let base_source = match input.get("baseUrl") {
            None | Some(Value::Null) => prev("baseUrl"),
            Some(value) => Some(value.clone()),
        };
        let base_url = js::normalize_base_url(base_source.as_ref())?;
        let model = match input.get("model") {
            Some(Value::String(model)) => Value::String(model.trim().to_string()),
            _ => prev("model").unwrap_or_else(|| json!("")),
        };
        let models = match input.get("models") {
            Some(Value::Array(items)) => Value::Array(items.iter().filter(|item| item.as_str().is_some_and(|s| !s.is_empty())).cloned().collect()),
            _ => prev("models").unwrap_or_else(|| json!([])),
        };
        let api_mode = if input.get("apiMode").and_then(Value::as_str) == Some("responses") { "responses" } else { "images" };
        let quality = match js::non_empty_str(input.get("quality")) {
            Some(quality) => json!(quality),
            None => prev("quality").unwrap_or_else(|| json!("high")),
        };
        let timeout = js::number(input.get("timeout").unwrap_or(&Value::Null));
        let timeout = if timeout > 0.0 { js::number_value(timeout) } else { prev("timeout").unwrap_or_else(|| js::number_value(DEFAULT_TIMEOUT_SECONDS)) };

        next.insert("id".into(), json!(id));
        next.insert("name".into(), json!(name));
        next.insert("provider".into(), json!("openai"));
        next.insert("baseUrl".into(), json!(base_url));
        next.insert("model".into(), model);
        next.insert("models".into(), models);
        next.insert("apiMode".into(), json!(api_mode));
        next.insert("quality".into(), quality);
        next.insert("timeout".into(), timeout);
        next.insert("updatedAt".into(), json!(now_iso()));
        // An omitted or empty apiKey keeps the stored one; an explicit null clears it.
        let key = match input.get("apiKey") {
            Some(Value::String(key)) if !key.is_empty() => json!(key),
            Some(Value::Null) => json!(""),
            _ => prev("apiKey").unwrap_or_else(|| json!("")),
        };
        next.insert("apiKey".into(), key);

        let next = Value::Object(next);
        match index {
            Some(i) => profiles[i] = next.clone(),
            None => profiles.push(next.clone()),
        }
        write_json_atomic(&self.profiles_file, &Value::Array(profiles)).await?;
        Ok(public_profile(&next))
    }

    pub async fn delete_profile(&self, id: &str) -> StudioResult<bool> {
        let _guard = self.profiles_lock.lock().await;
        let profiles = self.list_profiles().await?;
        let before = profiles.len();
        let next: Vec<Value> = profiles.into_iter().filter(|item| item.get("id").and_then(Value::as_str) != Some(id)).collect();
        if next.len() == before {
            return Ok(false);
        }
        write_json_atomic(&self.profiles_file, &Value::Array(next)).await?;
        Ok(true)
    }

    /// `findProfile(id)`: the profile with `id`, else the first one.
    pub async fn find_profile(&self, id: Option<&Value>) -> StudioResult<Option<Value>> {
        let profiles = self.list_profiles().await?;
        if let Some(id) = js::non_empty_str(id) {
            if let Some(hit) = profiles.iter().find(|item| item.get("id").and_then(Value::as_str) == Some(id)) {
                return Ok(Some(hit.clone()));
            }
        }
        Ok(profiles.into_iter().next())
    }

    async fn read_tasks(&self) -> StudioResult<Vec<Value>> {
        Ok(match read_json_or(&self.tasks_file, json!([])).await? {
            Value::Array(items) => items,
            _ => Vec::new(),
        })
    }

    /// `listTasks(limit)`: newest first, `limit` clamped to 1..1000.
    pub async fn list_tasks(&self, limit: f64) -> StudioResult<Vec<Value>> {
        let tasks = self.read_tasks().await?;
        let limit = limit.clamp(1.0, 1000.0) as usize;
        Ok(tasks.into_iter().take(limit).collect())
    }

    /// `addTask(task)`: upsert by id (new tasks go first), keep 1000.
    pub async fn add_task(&self, task: &Value) -> StudioResult<()> {
        let _guard = self.tasks_lock.lock().await;
        let mut list = self.read_tasks().await?;
        let id = task.get("id");
        match list.iter().position(|item| item.get("id") == id) {
            Some(index) => list[index] = task.clone(),
            None => list.insert(0, task.clone()),
        }
        list.truncate(1000);
        write_json_atomic(&self.tasks_file, &Value::Array(list)).await
    }

    pub async fn delete_task(&self, id: &str) -> StudioResult<bool> {
        let _guard = self.tasks_lock.lock().await;
        let list = self.read_tasks().await?;
        let before = list.len();
        let next: Vec<Value> = list.into_iter().filter(|item| item.get("id").and_then(Value::as_str) != Some(id)).collect();
        if next.len() == before {
            return Ok(false);
        }
        write_json_atomic(&self.tasks_file, &Value::Array(next)).await?;
        Ok(true)
    }

    /// `DELETE /history`: forget every task.
    pub async fn clear_tasks(&self) -> StudioResult<()> {
        let _guard = self.tasks_lock.lock().await;
        write_json_atomic(&self.tasks_file, &json!([])).await
    }

    /// `putImage(buffer)`: store by SHA-256 (one file per distinct image).
    pub async fn put_image(&self, buffer: &[u8]) -> StudioResult<StoredImage> {
        let mime = sniff_image_mime(buffer);
        let hash = Sha256::digest(buffer).iter().map(|b| format!("{b:02x}")).collect::<String>();
        let ext = extension_for(mime);
        let file = self.image_dir.join(format!("{hash}.{ext}"));
        if tokio::fs::metadata(&file).await.is_err() {
            tokio::fs::create_dir_all(&self.image_dir).await?;
            tokio::fs::write(&file, buffer).await?;
        }
        Ok(StoredImage { hash, ext, mime, bytes: buffer.len() })
    }

    /// `readImage(name)`: bytes and sniffed MIME, or `None` for bad names and missing files.
    pub async fn read_image(&self, name: &str) -> Option<(Vec<u8>, &'static str)> {
        if !IMAGE_NAME.is_match(name) {
            return None;
        }
        let buffer = tokio::fs::read(self.image_dir.join(name)).await.ok()?;
        let mime = sniff_image_mime(&buffer);
        Some((buffer, mime))
    }

    /// `pruneOrphanImages()`: delete image files no task refers to.
    pub async fn prune_orphan_images(&self) -> StudioResult<usize> {
        let tasks = self.read_tasks().await?;
        let mut keep = std::collections::HashSet::new();
        for task in &tasks {
            for image in task.get("images").and_then(Value::as_array).into_iter().flatten() {
                if js::truthy(image.get("hash")) {
                    let ext = match image.get("ext") {
                        None | Some(Value::Null) => "png".to_string(),
                        Some(ext) => js::string(ext),
                    };
                    keep.insert(format!("{}.{ext}", image.get("hash").map(js::string).unwrap_or_default()));
                }
            }
        }
        let mut entries = match tokio::fs::read_dir(&self.image_dir).await {
            Ok(entries) => entries,
            Err(_) => return Ok(0),
        };
        let mut removed = 0;
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if keep.contains(&name) {
                continue;
            }
            // `rm(file, { force: true })` without `recursive`: a folder is left
            // alone (the error is ignored) but still counted, as in the plugin.
            let _ = tokio::fs::remove_file(entry.path()).await;
            removed += 1;
        }
        Ok(removed)
    }

    /// `readInbox()`: images other tools recorded for the studio to import.
    pub async fn read_inbox(&self) -> StudioResult<Vec<Value>> {
        Ok(match read_json_or(&self.inbox_file, json!([])).await? {
            Value::Array(items) => items,
            _ => Vec::new(),
        })
    }
}

/// `seedProfile()`.
fn seed_profile() -> Value {
    json!({
        "id": "default-openai",
        "name": "OpenAI compatible",
        "provider": "openai",
        "baseUrl": "https://api.openai.com/v1",
        "model": "gpt-image-2.5-sunburst",
        "models": ["gpt-image-2.5-sunburst", "gpt-image-2"],
        "apiMode": "images",
        "quality": "high",
        "timeout": js::number_value(DEFAULT_TIMEOUT_SECONDS),
        "apiKey": "",
        "createdAt": now_iso(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_dates_look_right() {
        let now = now_iso();
        assert_eq!(now.len(), 24, "{now}");
        assert!(now.ends_with('Z') && now.starts_with("20"));
    }

    #[test]
    fn present_task_adds_urls() {
        let task = json!({ "id": "t", "images": [{ "hash": "ab", "ext": "jpg" }, { "url": "x" }] });
        let shown = present_task(&task);
        assert_eq!(shown["images"][0]["url"], "/plugins/dsh-gpt-image-playground/api/image/ab.jpg");
        assert_eq!(shown["images"][1]["url"], "x");
        assert_eq!(present_task(&json!(5)), json!(5));
    }

    #[tokio::test]
    async fn pruning_never_deletes_folders() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(&Paths::under(dir.path()));
        store.init().await.unwrap();
        let kept = store.put_image(b"\x89PNG\r\n\x1a\n-kept").await.unwrap();
        store.add_task(&json!({ "id": "t", "images": [kept.to_json()] })).await.unwrap();
        store.put_image(b"\x89PNG\r\n\x1a\n-orphan").await.unwrap();
        let folder = store.image_dir.join("nested");
        tokio::fs::create_dir_all(&folder).await.unwrap();
        tokio::fs::write(folder.join("inside.png"), b"x").await.unwrap();
        assert_eq!(store.prune_orphan_images().await.unwrap(), 2);
        assert!(folder.join("inside.png").exists(), "a folder in images/ must survive pruning");
        assert!(store.image_dir.join(format!("{}.png", kept.hash)).exists());
    }

    #[tokio::test]
    async fn seeds_and_saves_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(&Paths::under(dir.path()));
        store.init().await.unwrap();
        let profiles = store.list_profiles().await.unwrap();
        assert_eq!(profiles[0]["id"], "default-openai");
        let saved = store.save_profile(&json!({ "id": "default-openai", "apiKey": "sk-1234567890" })).await.unwrap();
        assert_eq!(saved["keyHint"], "sk-••••7890");
        assert_eq!(saved["baseUrl"], "https://api.openai.com/v1/");
        assert_eq!(saved["timeout"], 600);
        let kept = store.save_profile(&json!({ "id": "default-openai", "apiKey": "" })).await.unwrap();
        assert_eq!(kept["hasKey"], true);
        let cleared = store.save_profile(&json!({ "id": "default-openai", "apiKey": null })).await.unwrap();
        assert_eq!(cleared["hasKey"], false);
    }
}
