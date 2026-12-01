//! Library backups: save (streamed), list, download, delete and prune.

mod common;

use common::*;
use reqwest::Method;
use serde_json::{json, Value};

/// An empty zip archive (end-of-central-directory record only) with a local
/// file header in front so it passes the zip magic check.
fn zip_bytes(tag: u8) -> Vec<u8> {
    let mut bytes = vec![0x50, 0x4b, 0x03, 0x04];
    bytes.extend_from_slice(&[tag; 26]);
    bytes.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
    bytes.extend_from_slice(&[0; 18]);
    bytes
}

#[tokio::test]
async fn backups_round_trip() {
    for require_session in [false, true] {
        let test = TestServer::start(require_session).await;
        let api = format!("{BASE}/api");
        let dir = test.dir.path().join("library-backups");
        assert_eq!(test.post_json(&format!("{BASE}/settings"), json!({ "backupDir": dir.to_string_lossy() })).await.0, 200);
        assert_eq!(test.post_json(&format!("{BASE}/settings"), json!({ "backupKeep": 2 })).await.0, 200);

        let put = |name: &str, body: Vec<u8>, kind: &str| {
            send_json(test.request(Method::POST, &format!("{api}/backups?name={name}")).header("content-type", kind).body(body))
        };
        let first = "dsh-image-studio-backup_20261109-101500.zip";
        let (status, saved) = put(first, zip_bytes(1), "application/zip").await;
        assert_eq!(status, 200, "{saved}");
        assert_eq!(saved["name"], first);
        assert_eq!(saved["bytes"], zip_bytes(1).len());
        assert_eq!(saved["path"], dir.join(first).to_string_lossy().as_ref());
        assert_eq!(saved["pruned"], json!([]));
        assert_eq!(std::fs::read(dir.join(first)).unwrap(), zip_bytes(1));

        assert_eq!(put("dsh-image-studio-backup_20261109-101501.zip", zip_bytes(1), "text/plain").await.0, 415);
        assert_eq!(put("..%2Fevil.zip", zip_bytes(1), "application/zip").await, (400, json!({ "error": "invalid backup file name" })));
        assert_eq!(put("dsh-image-studio-backup_..%2F..%2Fx.zip", zip_bytes(1), "application/zip").await.0, 400);
        let (status, body) = put("dsh-image-studio-backup_20261109-101502.zip", b"hello world, definitely not a zip file".to_vec(), "application/zip").await;
        assert_eq!((status, body), (400, json!({ "error": "the upload is not a zip file" })));

        // Multi-part backups count once when pruning (keep = 2).
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let part1 = "dsh-image-studio-backup_20261109-111500_02parts_part01.zip";
        let part2 = "dsh-image-studio-backup_20261109-111500_02parts_part02.zip";
        assert_eq!(put(part1, zip_bytes(2), "application/zip").await.0, 200);
        assert_eq!(put(part2, zip_bytes(3), "application/zip").await.0, 200);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let newest = "dsh-image-studio-backup_20261109-121500.zip";
        let (status, saved) = put(newest, zip_bytes(4), "application/zip").await;
        assert_eq!(status, 200);
        assert_eq!(saved["pruned"], json!([first]));

        let (status, listed) = test.get_json(&format!("{api}/backups")).await;
        assert_eq!(status, 200);
        assert_eq!(listed["dir"], dir.to_string_lossy().as_ref());
        let names: Vec<&str> = listed["backups"].as_array().unwrap().iter().filter_map(|b| b["name"].as_str()).collect();
        assert_eq!(names.len(), 3);
        assert_eq!(names[0], newest);
        assert_eq!(listed["backups"][0]["bytes"], zip_bytes(4).len());
        assert_eq!(listed["backups"][0]["set"], "dsh-image-studio-backup_20261109-121500");

        let download = test.request(Method::GET, &format!("{api}/backups/{newest}")).send().await.unwrap();
        assert_eq!(download.status(), 200);
        assert_eq!(download.headers()["content-type"], "application/zip");
        assert_eq!(download.headers()["cache-control"], "no-store");
        assert_eq!(download.bytes().await.unwrap().to_vec(), zip_bytes(4));
        assert_eq!(test.get_json(&format!("{api}/backups/dsh-image-studio-backup_19990101-000000.zip")).await, (404, json!({ "error": "backup not found" })));
        assert_eq!(test.get_json(&format!("{api}/backups/..%2Fsettings.json")).await, (404, json!({ "error": "backup not found" })));

        assert_eq!(test.delete_json(&format!("{api}/backups/{newest}")).await, (200, json!({ "ok": true })));
        let (_, listed) = test.get_json(&format!("{api}/backups")).await;
        assert_eq!(listed["backups"].as_array().map(Vec::len), Some(2));
        let kept: Vec<Value> = listed["backups"].as_array().unwrap().to_vec();
        assert!(kept.iter().all(|b| b["set"] == "dsh-image-studio-backup_20261109-111500"));
    }
}
