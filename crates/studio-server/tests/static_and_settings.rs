//! Static app serving, `/settings` and `/settings/llm`.

mod common;

use common::*;
use reqwest::{Method, StatusCode};
use serde_json::json;

/// A content-hashed file from the real `app/assets` folder.
fn hashed_asset() -> String {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../app/assets");
    std::fs::read_dir(dir)
        .expect("app/assets")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .find(|name| name.ends_with(".js"))
        .expect("a js asset")
}

#[tokio::test]
async fn serves_the_app_with_spa_fallback_and_caching() {
    for require_session in [false, true] {
        let test = TestServer::start(require_session).await;
        let get = |path: String| test.client.get(test.url(&path)).send();

        let index = get(format!("{BASE}/app/index.html")).await.unwrap();
        assert_eq!(index.status(), StatusCode::OK);
        assert_eq!(index.headers()["content-type"], "text/html; charset=utf-8");
        assert_eq!(index.headers()["cache-control"], "no-store");
        let html = index.text().await.unwrap();
        assert!(html.contains("<html"));

        for path in [format!("{BASE}/app"), format!("{BASE}/app/"), format!("{BASE}/app/gallery/item-1")] {
            let page = get(path.clone()).await.unwrap();
            assert_eq!(page.status(), StatusCode::OK, "{path}");
            assert_eq!(page.text().await.unwrap(), html, "{path}");
        }

        let asset = hashed_asset();
        let script = get(format!("{BASE}/app/assets/{asset}")).await.unwrap();
        assert_eq!(script.status(), StatusCode::OK);
        assert_eq!(script.headers()["content-type"], "text/javascript; charset=utf-8");
        assert_eq!(script.headers()["cache-control"], "public, max-age=31536000, immutable");
        let manifest = get(format!("{BASE}/app/manifest.webmanifest")).await.unwrap();
        assert_eq!(manifest.headers()["content-type"], "application/manifest+json; charset=utf-8");

        let missing = get(format!("{BASE}/app/assets/does-not-exist.js")).await.unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(missing.json::<serde_json::Value>().await.unwrap(), json!({ "error": "not found" }));
        for path in ["/app/..%2F..%2FCargo.toml", "/app/assets/..%2f..%2findex.html", "/app/assets/x%5C..%5C..%5CCargo.toml"] {
            let traversal = get(format!("{BASE}{path}")).await.unwrap();
            assert_eq!(traversal.status(), StatusCode::NOT_FOUND, "{path}");
        }

        let head = test.client.head(test.url(&format!("{BASE}/app/index.html"))).send().await.unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(head.headers()["content-length"].to_str().unwrap(), html.len().to_string());
        assert!(head.bytes().await.unwrap().is_empty());

        let (status, body) = send_json(test.request(Method::DELETE, &format!("{BASE}/app/index.html"))).await;
        assert_eq!((status, body), (405, json!({ "error": "method not allowed" })));
    }
}

#[tokio::test]
async fn settings_read_and_validate() {
    let test = TestServer::start(true).await;
    let path = format!("{BASE}/settings");
    let (status, body) = test.get_json(&path).await;
    assert_eq!(status, 200);
    assert_eq!(body["proxyTarget"], "");
    assert_eq!(body["appRoute"], format!("{BASE}/app"));
    assert_eq!(body["proxyRoute"], format!("{BASE}/proxy"));
    assert_eq!(body["codexRoute"], format!("{BASE}/codex"));
    assert_eq!(body["codexBin"], "");
    assert_eq!(body["pluginVersion"], "9.9.9-test");
    assert_eq!(body["version"], "9.9.9-test");
    assert_eq!(body["appName"], "Image Studio");
    assert_eq!(body["backupKeep"], 10);
    assert_eq!(body["backupDir"], test.paths.default_backup_dir.to_string_lossy().as_ref());
    assert_eq!(body["dataDir"], test.paths.data_dir.to_string_lossy().as_ref());
    assert!(body["codexHome"].as_str().is_some_and(|home| !home.is_empty()));

    let plain = test.request(Method::POST, &path).header("content-type", "text/plain").body(r#"{"codexBin":"/bin/sh"}"#);
    assert_eq!(send_json(plain).await.0, 415);
    assert_eq!(test.post_json(&path, json!({ "codexBin": "/bin/sh" })).await.0, 400);
    assert_eq!(test.post_json(&path, json!({ "codexBin": "codex" })).await.0, 400);
    let bin = if cfg!(windows) { "C:\\tools\\codex.exe" } else { "/opt/tools/codex" };
    assert_eq!(test.post_json(&path, json!({ "codexBin": bin })).await, (200, json!({ "codexBin": bin })));

    assert_eq!(test.post_json(&path, json!({ "proxyTarget": "ftp://example.com" })).await.0, 400);
    assert_eq!(test.post_json(&path, json!({ "proxyTarget": "not a url" })).await.0, 400);
    let target = "https://api.example.com/v1";
    assert_eq!(test.post_json(&path, json!({ "proxyTarget": format!("  {target} ") })).await, (200, json!({ "proxyTarget": target })));
    // A body without known fields re-saves the current target.
    assert_eq!(test.post_json(&path, json!({})).await, (200, json!({ "proxyTarget": target })));

    assert_eq!(test.post_json(&path, json!({ "backupDir": "relative/folder" })).await.0, 400);
    let backups = test.dir.path().join("my-backups");
    let (status, saved) = test.post_json(&path, json!({ "backupDir": backups.to_string_lossy() })).await;
    assert_eq!(status, 200);
    assert_eq!(saved["backupDir"], backups.to_string_lossy().as_ref());
    for bad in [json!(0), json!(101), json!(2.5), json!("x")] {
        assert_eq!(test.post_json(&path, json!({ "backupKeep": bad })).await.0, 400, "{bad}");
    }
    assert_eq!(test.post_json(&path, json!({ "backupKeep": 5 })).await, (200, json!({ "backupKeep": 5 })));

    let (_, after) = test.get_json(&path).await;
    assert_eq!(after["proxyTarget"], target);
    assert_eq!(after["codexBin"], bin);
    assert_eq!(after["backupKeep"], 5);
    assert_eq!(after["backupDir"], backups.to_string_lossy().as_ref());

    // Persisted to settings.json.
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(test.paths.settings_file()).unwrap()).unwrap();
    assert_eq!(raw["proxyTarget"], target);
    assert_eq!(raw["backupKeep"], 5);

    let (status, body) = send_json(test.request(Method::PUT, &path)).await;
    assert_eq!((status, body), (405, json!({ "error": "method not allowed" })));
}

#[tokio::test]
async fn llm_settings_mask_keep_and_clear_the_key() {
    let test = TestServer::start(false).await;
    let path = format!("{BASE}/settings/llm");
    let (status, empty) = test.get_json(&path).await;
    assert_eq!(status, 200);
    assert_eq!(
        empty,
        json!({ "preset": "", "provider": "", "baseUrl": "", "model": "", "reasoningEfforts": [], "headers": {}, "hasKey": false, "keyHint": "" })
    );

    let plain = test.request(Method::POST, &path).header("content-type", "text/plain").body("{}");
    assert_eq!(send_json(plain).await.0, 415);
    assert_eq!(test.post_json(&path, json!({ "baseUrl": "ftp://x" })).await.0, 400);

    let (status, saved) = test
        .post_json(
            &path,
            json!({
                "preset": "deepseek", "provider": "DeepSeek", "baseUrl": "https://api.deepseek.com/v1", "model": "deepseek-chat",
                "reasoningEfforts": ["low", "high"], "headers": { "X-Title": "Image Studio" }, "apiKey": "sk-1234567890abcd",
            }),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(saved["hasKey"], true);
    assert_eq!(saved["keyHint"], "sk-••••abcd");
    assert_eq!(saved["reasoningEfforts"], json!(["low", "high"]));
    assert_eq!(saved["headers"], json!({ "X-Title": "Image Studio" }));
    assert!(saved.get("apiKey").is_none());

    // Omitted and empty keys keep the stored one.
    let (_, kept) = test.post_json(&path, json!({ "model": "deepseek-reasoner" })).await;
    assert_eq!((kept["keyHint"].clone(), kept["model"].clone()), (json!("sk-••••abcd"), json!("deepseek-reasoner")));
    let (_, kept) = test.post_json(&path, json!({ "apiKey": "" })).await;
    assert_eq!(kept["hasKey"], true);
    let (_, short) = test.post_json(&path, json!({ "apiKey": "short" })).await;
    assert_eq!(short["keyHint"], "••••");

    let (_, cleared) = test.post_json(&path, json!({ "apiKey": null })).await;
    assert_eq!((cleared["hasKey"].clone(), cleared["keyHint"].clone()), (json!(false), json!("")));
    let (_, read) = test.get_json(&path).await;
    assert_eq!(read, cleared);

    // The agent info reports the model as available once configured (no route call needed to check).
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(test.paths.settings_file()).unwrap()).unwrap();
    assert_eq!(raw["llm"]["baseUrl"], "https://api.deepseek.com/v1");
    assert_eq!(raw["llm"]["apiKey"], "");

    // Testing an unconfigured model fails without a network call.
    let (_, unset) = test.post_json(&path, json!({ "baseUrl": "" })).await;
    assert_eq!(unset["baseUrl"], "");
    let (status, tested) = test.post_json(&format!("{path}/test"), json!({})).await;
    assert_eq!(status, 200);
    assert_eq!(tested["ok"], false);
}
