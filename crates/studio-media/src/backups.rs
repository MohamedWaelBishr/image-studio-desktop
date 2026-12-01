//! Library backup zip files (port of saveBackup/listBackups/pruneBackups in
//! `lib/index.js:92-163`).
//!
//! The studio writes `dsh-image-studio-backup_<time>[_NNparts_partNN].zip`;
//! a backup can be several zip parts that share the time stamp (a "set").

use crate::cleanup::CleanupGuard;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use regex::Regex;
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use studio_core::util::random_hex;
use studio_core::{StudioError, StudioResult};
use tokio::io::AsyncWriteExt;

pub const MAX_BACKUP_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// `BACKUP_NAME` (index.js:94). `\d` is ASCII-only in JavaScript, hence `[0-9]`.
static BACKUP_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^dsh-image-studio-backup_[0-9A-Za-z_-]{6,40}(_[0-9]{2}parts_part[0-9]{2})?\.zip$")
        .unwrap_or_else(|error| panic!("invalid built-in regex: {error}"))
});
static SET_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"_[0-9]{2}parts_part[0-9]{2}\.zip$|\.zip$").unwrap_or_else(|error| panic!("invalid built-in regex: {error}"))
});

/// `BACKUP_NAME.test(name)`.
pub fn is_valid_name(name: &str) -> bool {
    BACKUP_NAME.is_match(name)
}

/// `backupSetOf(name)` (index.js:96): the name without its part suffix and `.zip`.
pub fn backup_set_of(name: &str) -> String {
    SET_SUFFIX.replacen(name, 1, "").into_owned()
}

/// One backup file found by [`list`].
#[derive(Debug, Clone)]
struct Item {
    name: String,
    set: String,
    bytes: u64,
    /// `stat.mtimeMs`: milliseconds since the epoch, with the sub-millisecond part.
    modified_ms: f64,
}

impl Item {
    fn to_json(&self) -> Value {
        json!({ "name": self.name, "set": self.set, "bytes": self.bytes, "modifiedAt": js_number(self.modified_ms) })
    }
}

/// A float as JavaScript's `JSON.stringify` writes it (no `.0` on whole numbers).
fn js_number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn mtime_ms(meta: &std::fs::Metadata) -> f64 {
    let Ok(modified) = meta.modified() else { return 0.0 };
    match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(since) => since.as_secs() as f64 * 1000.0 + f64::from(since.subsec_nanos()) / 1e6,
        Err(before) => {
            let before = before.duration();
            -(before.as_secs() as f64 * 1000.0 + f64::from(before.subsec_nanos()) / 1e6)
        }
    }
}

/// Collation weights approximating ICU's root collation (what `localeCompare`
/// uses) for the characters a backup name can hold: `_` < `-` < `.` < digits <
/// letters, letters case-insensitive first and lowercase before uppercase.
fn collation_key(name: &str) -> (Vec<u32>, Vec<u8>) {
    name.chars()
        .map(|c| {
            let primary = match c {
                '_' => 1,
                '-' => 2,
                '.' => 3,
                '0'..='9' => 10 + (c as u32 - '0' as u32),
                'a'..='z' => 100 + (c as u32 - 'a' as u32),
                'A'..='Z' => 100 + (c as u32 - 'A' as u32),
                other => 1000 + other as u32,
            };
            (primary, u8::from(c.is_ascii_uppercase()))
        })
        .unzip()
}

/// `a.localeCompare(b)` for backup names.
fn locale_compare(a: &str, b: &str) -> Ordering {
    let (a_primary, a_case) = collation_key(a);
    let (b_primary, b_case) = collation_key(b);
    a_primary.cmp(&b_primary).then_with(|| a_case.cmp(&b_case)).then_with(|| a.cmp(b))
}

async fn list_items(dir: &Path) -> Vec<Item> {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else { return Vec::new() };
    let mut items = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
        if !is_valid_name(&name) {
            continue;
        }
        // `stat` follows symbolic links, like the plugin's.
        let Ok(meta) = tokio::fs::metadata(dir.join(&name)).await else { continue };
        items.push(Item { set: backup_set_of(&name), bytes: meta.len(), modified_ms: mtime_ms(&meta), name });
    }
    items.sort_by(|a, b| {
        b.modified_ms.partial_cmp(&a.modified_ms).unwrap_or(Ordering::Equal).then_with(|| locale_compare(&b.name, &a.name))
    });
    items
}

/// Backups in `dir`, newest first: `[{ name, set, bytes, modifiedAt }]`.
///
/// Ties on the modification time are ordered by name, descending. A missing
/// or unreadable folder gives an empty list.
pub async fn list(dir: &Path) -> Vec<Value> {
    list_items(dir).await.iter().map(Item::to_json).collect()
}

/// Stream a zip upload to `<dir>/<name>` via a temp file. Errors carry status
/// 413 (too large) or 400 (not a zip). Returns `{ name, path, bytes }`.
///
/// The temp file (`<name>.part-<random>`) is removed on any failure and when
/// the future is dropped, so a cut-off upload leaves nothing behind. An
/// invalid `name` is refused with 400 `invalid backup file name` (the route
/// checks this too).
pub async fn save<S, E>(dir: &Path, name: &str, body: S) -> StudioResult<Value>
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin,
    E: std::fmt::Display,
{
    save_with_limit(dir, name, body, MAX_BACKUP_BYTES).await
}

async fn save_with_limit<S, E>(dir: &Path, name: &str, mut body: S, limit: u64) -> StudioResult<Value>
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin,
    E: std::fmt::Display,
{
    if !is_valid_name(name) {
        return Err(StudioError::status(400, "invalid backup file name"));
    }
    tokio::fs::create_dir_all(dir).await?;
    let target = dir.join(name);
    let mut temp = OsString::from(target.as_os_str());
    temp.push(format!(".part-{}", random_hex(4)));
    let temp = PathBuf::from(temp);
    let guard = CleanupGuard::new(&temp);
    let result = async {
        let mut file = tokio::fs::File::create(&temp).await?;
        let mut bytes: u64 = 0;
        let mut head: Vec<u8> = Vec::with_capacity(4);
        let written = async {
            while let Some(chunk) = body.next().await {
                let chunk = chunk.map_err(|error| StudioError::new(error.to_string()))?;
                bytes += chunk.len() as u64;
                if bytes > limit {
                    return Err(StudioError::status(413, "backup is larger than 2 GB"));
                }
                if head.len() < 4 {
                    let take = (4 - head.len()).min(chunk.len());
                    head.extend_from_slice(&chunk[..take]);
                }
                file.write_all(&chunk).await?;
            }
            Ok(())
        }
        .await;
        // Finish tokio's background write and close the file even on failure,
        // so the temp file can be deleted (Windows refuses to delete open files).
        let flushed = file.flush().await;
        drop(file);
        written?;
        flushed?;
        if bytes < 22 || head != [0x50, 0x4b, 0x03, 0x04] {
            return Err(StudioError::status(400, "the upload is not a zip file"));
        }
        tokio::fs::rename(&temp, &target).await?;
        Ok(bytes)
    }
    .await;
    match result {
        Ok(bytes) => {
            let mut guard = guard;
            guard.disarm();
            Ok(json!({ "name": name, "path": target.to_string_lossy(), "bytes": bytes }))
        }
        Err(error) => {
            guard.cleanup().await;
            Err(error)
        }
    }
}

/// Keep the newest `keep` backup sets; returns removed file names
/// (`pruneBackups`, index.js:152). A multi-part backup counts once.
pub async fn prune(dir: &Path, keep: usize) -> StudioResult<Vec<String>> {
    let items = list_items(dir).await;
    let mut sets: Vec<&str> = Vec::new();
    for item in &items {
        if !sets.contains(&item.set.as_str()) {
            sets.push(&item.set);
        }
    }
    let drop: Vec<&str> = sets.into_iter().skip(keep).collect();
    let mut removed = Vec::new();
    for item in &items {
        if !drop.contains(&item.set.as_str()) {
            continue;
        }
        match tokio::fs::remove_file(dir.join(&item.name)).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        removed.push(item.name.clone());
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;

    fn chunks(parts: Vec<Vec<u8>>) -> impl Stream<Item = Result<Bytes, Infallible>> + Send + Unpin {
        futures::stream::iter(parts.into_iter().map(|part| Ok(Bytes::from(part))))
    }

    fn zip_bytes() -> Vec<u8> {
        let mut bytes = vec![0x50, 0x4b, 0x03, 0x04];
        bytes.resize(64, 0);
        bytes
    }

    fn name(stamp: &str) -> String {
        format!("dsh-image-studio-backup_{stamp}.zip")
    }

    #[test]
    fn names_and_sets() {
        assert!(is_valid_name("dsh-image-studio-backup_2024-05-01T10-00-00.zip"));
        assert!(is_valid_name("dsh-image-studio-backup_2024-05-01T10-00-00_03parts_part01.zip"));
        assert!(!is_valid_name("dsh-image-studio-backup_abc.zip"));
        assert!(!is_valid_name("dsh-image-studio-backup_2024-05-01/../x.zip"));
        assert!(!is_valid_name("dsh-image-studio-backup_2024-05-01.zip\n"));
        assert!(!is_valid_name("dsh-image-studio-backup_2024\u{0661}\u{0662}05-01.zip"));
        assert!(!is_valid_name("other_2024-05-01T10-00-00.zip"));
        assert_eq!(backup_set_of("dsh-image-studio-backup_2024-05-01_03parts_part02.zip"), "dsh-image-studio-backup_2024-05-01");
        assert_eq!(backup_set_of("dsh-image-studio-backup_2024-05-01.zip"), "dsh-image-studio-backup_2024-05-01");
    }

    #[test]
    fn locale_order_matches_node() {
        // node: [...].sort((a, b) => a.localeCompare(b))
        let mut names = vec!["b_x", "b-x", "b.x", "b0x", "bAx", "bax", "B_x", "bx", "b9x", "bZx", "bzx"];
        names.sort_by(|a, b| locale_compare(a, b));
        assert_eq!(names, ["b_x", "B_x", "b-x", "b.x", "b0x", "b9x", "bax", "bAx", "bx", "bzx", "bZx"]);
    }

    #[test]
    fn js_numbers() {
        assert_eq!(js_number(1_700_000_000_000.0).to_string(), "1700000000000");
        assert_eq!(js_number(1_700_000_000_000.25).to_string(), "1700000000000.25");
        // Before 1970 (JSON.stringify(-1000) is "-1000").
        assert_eq!(js_number(-1_000.0).to_string(), "-1000");
    }

    #[tokio::test]
    async fn save_writes_the_file_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let backups = dir.path().join("nested/backups");
        let file = name("2024-05-01T10-00-00");
        let body = zip_bytes();
        let saved = save(&backups, &file, chunks(vec![body[..2].to_vec(), body[2..].to_vec()])).await.unwrap();
        assert_eq!(saved["name"], file.as_str());
        assert_eq!(saved["bytes"], 64);
        assert_eq!(saved["path"], backups.join(&file).to_string_lossy().as_ref());
        assert_eq!(std::fs::read(backups.join(&file)).unwrap(), body);
        assert_eq!(std::fs::read_dir(&backups).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn save_refuses_non_zip_and_too_large() {
        let dir = tempfile::tempdir().unwrap();
        let file = name("2024-05-01T10-00-00");

        let error = save(dir.path(), &file, chunks(vec![b"not a zip at all, definitely not".to_vec()])).await.unwrap_err();
        assert_eq!((error.status, error.message.as_str()), (Some(400), "the upload is not a zip file"));

        let error = save(dir.path(), &file, chunks(vec![vec![0x50, 0x4b, 0x03, 0x04]])).await.unwrap_err();
        assert_eq!(error.status, Some(400), "shorter than an empty zip");

        let error = save_with_limit(dir.path(), &file, chunks(vec![zip_bytes(), zip_bytes()]), 100).await.unwrap_err();
        assert_eq!((error.status, error.message.as_str()), (Some(413), "backup is larger than 2 GB"));

        let error = save(dir.path(), "../escape.zip", chunks(vec![zip_bytes()])).await.unwrap_err();
        assert_eq!(error.status, Some(400));

        let failing = futures::stream::iter(vec![Ok(Bytes::from(zip_bytes())), Err("aborted")]);
        let error = save(dir.path(), &file, failing).await.unwrap_err();
        assert_eq!((error.status, error.message.as_str()), (None, "aborted"));

        tokio::task::yield_now().await;
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "temp files are removed");
    }

    fn touch(dir: &Path, file: &str, seconds: u64) {
        let path = dir.join(file);
        std::fs::write(&path, zip_bytes()).unwrap();
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(when).unwrap();
    }

    #[tokio::test]
    async fn list_and_prune() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        touch(d, &name("2024-01-01"), 1_000);
        touch(d, &name("2024-01-02_02parts_part01"), 2_000);
        touch(d, &name("2024-01-02_02parts_part02"), 2_000);
        touch(d, &name("2024-01-03"), 3_000);
        touch(d, &name("2024-01-0A"), 3_000);
        touch(d, "notes.txt", 4_000);

        let listed = list(d).await;
        let names: Vec<&str> = listed.iter().map(|item| item["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                name("2024-01-0A"),
                name("2024-01-03"),
                name("2024-01-02_02parts_part02"),
                name("2024-01-02_02parts_part01"),
                name("2024-01-01"),
            ]
        );
        assert_eq!(listed[0]["modifiedAt"], 3_000_000);
        assert_eq!(listed[0]["bytes"], 64);
        assert_eq!(listed[2]["set"], "dsh-image-studio-backup_2024-01-02");

        let removed = prune(d, 3).await.unwrap();
        assert_eq!(removed, [name("2024-01-01")]);
        let removed = prune(d, 2).await.unwrap();
        assert_eq!(removed, [name("2024-01-02_02parts_part02"), name("2024-01-02_02parts_part01")]);
        assert_eq!(list(d).await.len(), 2);
        assert!(d.join("notes.txt").exists());
        assert!(list(&d.join("missing")).await.is_empty());
        assert!(prune(&d.join("missing"), 1).await.unwrap().is_empty());
    }
}
