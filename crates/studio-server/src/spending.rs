//! Text model spending history (`<data>/spending.json`).
//!
//! DeepSeek reports a balance but no per-call cost, so the server keeps a
//! snapshot of the balance whenever it reads one and it changed. The studio
//! works out spending from the drops between consecutive snapshots of one
//! series (account + currency): increases are top-ups, and a different account
//! (another API key) is a different series.
//!
//! Rules that keep the drops honest:
//! - a reading that started before the reading already recorded for its series
//!   is stale (two checks overlapped) and is dropped (`Recorder::started`);
//! - `at` never decreases in the file, even when the wall clock goes back;
//! - pruning by age or count keeps each series' newest older snapshot as its
//!   baseline, so a balance that sat unchanged for months still has something
//!   to subtract the next spend from;
//! - an unreadable file is moved aside (`spending.json.corrupt-<ms>`), never
//!   silently overwritten;
//! - the file is private to the user (0600 on Unix), like settings.json.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;
use studio_core::{StudioError, StudioResult};

/// Snapshots older than this are dropped (each series keeps one baseline).
pub const KEEP_MS: u64 = 90 * 24 * 60 * 60 * 1000;
/// Cap on stored snapshots (each series keeps its newest one).
pub const MAX_SNAPSHOTS: usize = 20_000;

/// An opaque, stable id for the account behind an API key: never the key itself.
pub fn account_id(api_key: &str) -> String {
    let digest = Sha256::digest(format!("image-studio-account:{}", api_key.trim()).as_bytes());
    digest.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// One balance figure from one reading.
#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub currency: String,
    pub total: f64,
    pub granted: f64,
    pub topped_up: f64,
}

/// Held behind `AppState::spending`: serialises file access and remembers when
/// the reading behind each series' last snapshot started.
#[derive(Default)]
pub struct Recorder {
    started: HashMap<String, Instant>,
}

fn series_key(account: &str, currency: &str) -> String {
    format!("{account}\u{0}{currency}")
}

fn valid(snapshot: &Value) -> bool {
    snapshot.get("at").and_then(Value::as_u64).is_some()
        && snapshot.get("currency").and_then(Value::as_str).is_some_and(|c| !c.is_empty())
        && snapshot.get("total").and_then(Value::as_f64).is_some_and(f64::is_finite)
        && snapshot.get("account").and_then(Value::as_str).is_some()
}

/// Snapshots from the file, oldest first, malformed entries dropped. A file
/// that is not JSON (or not `{ snapshots: [...] }`) is moved aside with a
/// warning and an empty history is returned.
pub async fn load(file: &Path) -> StudioResult<Vec<Value>> {
    let bytes = match tokio::fs::read(file).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let list = serde_json::from_slice::<Value>(&bytes).ok().and_then(|data| data.get("snapshots").and_then(Value::as_array).cloned());
    match list {
        Some(list) => Ok(list.into_iter().filter(valid).collect()),
        None => {
            let aside = file.with_extension(format!("json.corrupt-{}", studio_core::util::unix_millis()));
            tracing::warn!("spending history {} is unreadable; moved it to {}", file.display(), aside.display());
            tokio::fs::rename(file, &aside).await?;
            Ok(Vec::new())
        }
    }
}

/// Drop snapshots older than `KEEP_MS` before the newest one, and the oldest
/// beyond `MAX_SNAPSHOTS`, but always keep each series' newest snapshot from
/// before the cutoff (its baseline) and each series' newest snapshot overall.
/// Pruning is relative to the newest stored time, so a clock that jumps
/// forward cannot wipe the history in one go.
pub fn prune(snapshots: &mut Vec<Value>) {
    let Some(newest) = snapshots.iter().filter_map(|s| s["at"].as_u64()).max() else { return };
    let cutoff = newest.saturating_sub(KEEP_MS);
    let key = |s: &Value| series_key(s["account"].as_str().unwrap_or(""), s["currency"].as_str().unwrap_or(""));
    // Newest index per series, overall and before the cutoff (the list is in time order).
    let mut last: HashMap<String, usize> = HashMap::new();
    let mut baseline: HashMap<String, usize> = HashMap::new();
    for (index, s) in snapshots.iter().enumerate() {
        last.insert(key(s), index);
        if s["at"].as_u64().unwrap_or(0) < cutoff {
            baseline.insert(key(s), index);
        }
    }
    let protected: HashSet<usize> = last.values().chain(baseline.values()).copied().collect();
    let mut keep: Vec<bool> = snapshots.iter().enumerate().map(|(i, s)| protected.contains(&i) || s["at"].as_u64().unwrap_or(0) >= cutoff).collect();
    let mut kept = keep.iter().filter(|k| **k).count();
    for (index, flag) in keep.iter_mut().enumerate() {
        if kept <= MAX_SNAPSHOTS {
            break;
        }
        if *flag && !last.values().any(|&l| l == index) {
            *flag = false;
            kept -= 1;
        }
    }
    let mut index = 0;
    snapshots.retain(|_| {
        let flag = keep[index];
        index += 1;
        flag
    });
}

/// Add a snapshot for each reading whose total differs from the last snapshot of
/// its series. `started` is when the reading's request was sent: a reading that
/// started before the one recorded last for its series lost a race and is
/// dropped. Returns whether the list changed.
pub fn merge(recorder: &mut Recorder, snapshots: &mut Vec<Value>, account: &str, readings: &[Reading], started: Instant, now_ms: u64) -> bool {
    let newest = snapshots.iter().filter_map(|s| s["at"].as_u64()).max().unwrap_or(0);
    let at = now_ms.max(newest);
    let mut changed = false;
    for reading in readings.iter().filter(|r| r.total.is_finite() && !r.currency.is_empty()) {
        let key = series_key(account, &reading.currency);
        if recorder.started.get(&key).is_some_and(|previous| started < *previous) {
            continue;
        }
        let last = snapshots
            .iter()
            .rev()
            .find(|s| s["account"].as_str() == Some(account) && s["currency"].as_str() == Some(reading.currency.as_str()))
            .and_then(|s| s["total"].as_f64());
        recorder.started.insert(key, started);
        // Amounts come as decimal strings with cents; compare at sub-cent precision.
        if last.is_some_and(|value| (value - reading.total).abs() < 1e-6) {
            continue;
        }
        snapshots.push(json!({
            "at": at,
            "currency": reading.currency,
            "total": reading.total,
            "granted": reading.granted,
            "toppedUp": reading.topped_up,
            "account": account,
        }));
        changed = true;
    }
    let before = snapshots.len();
    prune(snapshots);
    changed || snapshots.len() != before
}

/// Record one balance reading (call with the `AppState::spending` lock held).
pub async fn record(recorder: &mut Recorder, file: &Path, account: &str, readings: &[Reading], started: Instant, now_ms: u64) -> StudioResult<()> {
    let mut snapshots = load(file).await?;
    if merge(recorder, &mut snapshots, account, readings, started, now_ms) {
        write_private(file, &json!({ "version": 1, "snapshots": snapshots })).await?;
    }
    Ok(())
}

/// Write `value` atomically to a file only the user can read (0600 on Unix,
/// set on the temporary file before the rename, so it is never readable by others).
async fn write_private(file: &Path, value: &Value) -> StudioResult<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    let file: PathBuf = file.to_path_buf();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::Write;
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temp = file.with_extension(format!("{}.tmp", studio_core::util::random_hex(6)));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let result = (|| {
            let mut handle = options.open(&temp)?;
            handle.write_all(text.as_bytes())?;
            handle.sync_all()?;
            drop(handle);
            let mut attempt = 0;
            loop {
                match std::fs::rename(&temp, &file) {
                    Ok(()) => return Ok(()),
                    // Windows: the target may be briefly open elsewhere.
                    Err(_) if cfg!(windows) && attempt < 5 => {
                        attempt += 1;
                        std::thread::sleep(std::time::Duration::from_millis(20 * attempt));
                    }
                    Err(error) => return Err(error),
                }
            }
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    })
    .await
    .map_err(|e| StudioError::new(e.to_string()))??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn cny(total: f64) -> Vec<Reading> {
        vec![Reading { currency: "CNY".into(), total, granted: 0.0, topped_up: total }]
    }

    fn totals(list: &[Value]) -> Vec<f64> {
        list.iter().map(|s| s["total"].as_f64().unwrap()).collect()
    }

    #[test]
    fn records_only_changes() {
        let (mut rec, mut list, t0) = (Recorder::default(), Vec::new(), Instant::now());
        assert!(merge(&mut rec, &mut list, "a", &cny(110.0), t0, 1_000));
        assert!(!merge(&mut rec, &mut list, "a", &cny(110.0), t0 + Duration::from_millis(1), 2_000));
        assert!(merge(&mut rec, &mut list, "a", &cny(109.5), t0 + Duration::from_millis(2), 3_000));
        // Another account with the same balance is its own series.
        assert!(merge(&mut rec, &mut list, "b", &cny(109.5), t0 + Duration::from_millis(3), 4_000));
        assert_eq!(totals(&list), vec![110.0, 109.5, 109.5]);
        assert_eq!(list[2]["account"], "b");
        assert_eq!(list[1]["toppedUp"], 109.5);
    }

    #[test]
    fn a_stale_reading_that_lost_the_race_is_dropped() {
        let (mut rec, mut list, t0) = (Recorder::default(), Vec::new(), Instant::now());
        merge(&mut rec, &mut list, "a", &cny(100.0), t0, 1_000);
        // R2 started later and finished first; R1 (started earlier) finishes afterwards.
        merge(&mut rec, &mut list, "a", &cny(99.5), t0 + Duration::from_millis(20), 2_000);
        assert!(!merge(&mut rec, &mut list, "a", &cny(100.0), t0 + Duration::from_millis(10), 3_000));
        assert_eq!(totals(&list), vec![100.0, 99.5]);
    }

    #[test]
    fn time_never_goes_backwards() {
        let (mut rec, mut list, t0) = (Recorder::default(), Vec::new(), Instant::now());
        merge(&mut rec, &mut list, "a", &cny(100.0), t0, 10_000);
        merge(&mut rec, &mut list, "a", &cny(99.0), t0 + Duration::from_millis(1), 5_000);
        assert_eq!(list[1]["at"], 10_000);
    }

    #[test]
    fn pruning_keeps_each_series_baseline() {
        let (mut rec, mut list, t0) = (Recorder::default(), Vec::new(), Instant::now());
        merge(&mut rec, &mut list, "a", &cny(100.0), t0, 1_000);
        merge(&mut rec, &mut list, "a", &cny(100.0), t0 + Duration::from_millis(1), 2_000);
        // 95 days later the balance finally drops: the 100.00 stays as the baseline.
        merge(&mut rec, &mut list, "a", &cny(99.0), t0 + Duration::from_millis(2), 1_000 + 95 * 24 * 3_600_000);
        assert_eq!(totals(&list), vec![100.0, 99.0]);
        // Older snapshots in between are pruned, the newest pre-cutoff one is kept.
        let mut long = vec![
            json!({ "at": 1u64, "currency": "CNY", "total": 3.0, "account": "a" }),
            json!({ "at": 2u64, "currency": "CNY", "total": 2.0, "account": "a" }),
            json!({ "at": KEEP_MS + 10, "currency": "CNY", "total": 1.0, "account": "a" }),
        ];
        prune(&mut long);
        assert_eq!(totals(&long), vec![2.0, 1.0]);
    }

    #[test]
    fn the_count_cap_keeps_the_newest_of_each_series() {
        let mut many: Vec<Value> = vec![json!({ "at": 0u64, "currency": "USD", "total": 5.0, "account": "b" })];
        many.extend((1..=MAX_SNAPSHOTS as u64).map(|i| json!({ "at": i, "currency": "CNY", "total": i as f64, "account": "a" })));
        prune(&mut many);
        assert_eq!(many.len(), MAX_SNAPSHOTS);
        assert_eq!(many[0]["account"], "b", "the only snapshot of series b survives the cap");
        assert_eq!(many.last().unwrap()["total"], MAX_SNAPSHOTS as f64);
    }

    #[test]
    fn account_ids_are_stable_and_opaque() {
        let id = account_id(" sk-abcdef1234567890 ");
        assert_eq!(id, account_id("sk-abcdef1234567890"));
        assert_eq!(id.len(), 12);
        assert!(!id.contains("abcdef12"));
        assert_ne!(id, account_id("sk-other"));
    }

    async fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("studio-spending-{}", studio_core::util::random_hex(6)));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        dir
    }

    #[tokio::test]
    async fn record_round_trips_privately_and_skips_malformed_entries() {
        let dir = temp_dir().await;
        let file = dir.join("spending.json");
        tokio::fs::write(&file, r#"{"snapshots":[{"at":5,"currency":"CNY","total":"x","account":"a"}]}"#).await.unwrap();
        let (mut rec, t0) = (Recorder::default(), Instant::now());
        record(&mut rec, &file, "a", &cny(10.0), t0, 1_000).await.unwrap();
        record(&mut rec, &file, "a", &cny(10.0), t0 + Duration::from_millis(1), 2_000).await.unwrap();
        record(&mut rec, &file, "a", &cny(9.0), t0 + Duration::from_millis(2), 3_000).await.unwrap();
        assert_eq!(totals(&load(&file).await.unwrap()), vec![10.0, 9.0]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn an_unreadable_file_is_moved_aside_not_overwritten() {
        let dir = temp_dir().await;
        let file = dir.join("spending.json");
        tokio::fs::write(&file, b"{ not json").await.unwrap();
        let mut rec = Recorder::default();
        record(&mut rec, &file, "a", &cny(10.0), Instant::now(), 1_000).await.unwrap();
        let mut names = Vec::new();
        let mut entries = tokio::fs::read_dir(&dir).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            names.push(entry.file_name().to_string_lossy().to_string());
        }
        let aside = names.iter().find(|n| n.starts_with("spending.json.corrupt-")).expect("the bad file is kept");
        assert_eq!(tokio::fs::read(dir.join(aside)).await.unwrap(), b"{ not json");
        assert_eq!(totals(&load(&file).await.unwrap()), vec![10.0]);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
