//! Profiles, generation against a fake Images API, history and images, inbox, me.

mod common;

use axum::extract::{Multipart, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use common::*;
use reqwest::Method;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

/// One multipart field the fake saw: name, file name, content type, size.
type Field = (String, Option<String>, Option<String>, usize);

/// What the fake upstream saw.
#[derive(Default)]
struct Seen {
    generations: Vec<(String, Value)>,
    edits: Vec<Vec<Field>>,
}

type Shared = Arc<Mutex<Seen>>;

async fn fake_upstream() -> (String, Shared) {
    let seen: Shared = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let result_url = format!("{origin}/result.png");
    let b64 = base64::engine::general_purpose::STANDARD.encode(PNG);
    let router = Router::new()
        .route(
            "/v1/images/generations",
            post(move |State(seen): State<Shared>, headers: HeaderMap, Json(body): Json<Value>| {
                let b64 = b64.clone();
                async move {
                    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                    seen.lock().unwrap().generations.push((auth, body.clone()));
                    if body["prompt"] == "PLEASE_FAIL" {
                        return (axum::http::StatusCode::BAD_REQUEST, Json(json!({ "error": { "message": "upstream exploded" } })));
                    }
                    let n = body["n"].as_u64().unwrap_or(1) as usize;
                    let data: Vec<Value> = (0..n).map(|i| json!({ "b64_json": b64, "revised_prompt": format!("revised {i}") })).collect();
                    (axum::http::StatusCode::OK, Json(json!({ "created": 1, "data": data })))
                }
            }),
        )
        .route(
            "/v1/images/edits",
            post(move |State(seen): State<Shared>, mut form: Multipart| async move {
                let mut fields = Vec::new();
                while let Ok(Some(field)) = form.next_field().await {
                    let name = field.name().unwrap_or("").to_string();
                    let file = field.file_name().map(str::to_string);
                    let kind = field.content_type().map(str::to_string);
                    let bytes = field.bytes().await.unwrap_or_default();
                    fields.push((name, file, kind, bytes.len()));
                }
                seen.lock().unwrap().edits.push(fields);
                Json(json!({ "data": [{ "url": result_url }, result_url] }))
            }),
        )
        .route("/result.png", get(|| async { PNG.to_vec() }))
        .route("/v1/models", get(|| async { Json(json!({ "data": [] })) }))
        .with_state(seen.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (origin, seen)
}

#[tokio::test]
async fn profiles_crud_and_seeded_default() {
    let test = TestServer::start(false).await;
    let api = format!("{BASE}/api");
    let (status, list) = test.get_json(&format!("{api}/profiles")).await;
    assert_eq!(status, 200);
    let seeded = &list["profiles"][0];
    assert_eq!(seeded["id"], "default-openai");
    assert_eq!(seeded["name"], "OpenAI compatible");
    assert_eq!(seeded["models"], json!(["gpt-image-2.5-sunburst", "gpt-image-2"]));
    assert_eq!(seeded["timeout"], 600);
    assert_eq!((seeded["hasKey"].clone(), seeded["keyHint"].clone()), (json!(false), json!("")));

    let (status, saved) = test.post_json(&format!("{api}/profiles"), json!({ "name": "  Mine ", "baseUrl": "https://x.test", "model": " m1 ", "apiKey": "sk-abcdefghijk", "apiMode": "responses", "timeout": "30" })).await;
    assert_eq!(status, 200);
    let profile = &saved["profile"];
    assert_eq!(profile["name"], "Mine");
    assert_eq!(profile["baseUrl"], "https://x.test/v1/");
    assert_eq!(profile["model"], "m1");
    assert_eq!(profile["apiMode"], "responses");
    assert_eq!(profile["timeout"], 30);
    assert_eq!(profile["keyHint"], "sk-••••hijk");
    assert!(profile.get("apiKey").is_none());
    let id = profile["id"].as_str().unwrap().to_string();

    // The stored file has the key; the API never shows it.
    let stored: Value = serde_json::from_slice(&std::fs::read(test.paths.profiles_file()).unwrap()).unwrap();
    assert_eq!(stored[1]["apiKey"], "sk-abcdefghijk");

    // A profile without a base URL is an error (500 like the plugin).
    let (status, body) = test.post_json(&format!("{api}/profiles"), json!({ "name": "x" })).await;
    assert_eq!((status, body), (500, json!({ "error": "baseUrl is required" })));
    let (status, body) = send_json(test.request(Method::POST, &format!("{api}/profiles")).header("content-type", "application/json").body("{nope")).await;
    assert_eq!((status, body), (500, json!({ "error": "request body must be JSON" })));

    assert_eq!(test.delete_json(&format!("{api}/profiles/{id}")).await, (200, json!({ "ok": true })));
    assert_eq!(test.delete_json(&format!("{api}/profiles/{id}")).await, (404, json!({ "ok": false })));
    assert_eq!(test.get_json(&format!("{api}/nope")).await, (404, json!({ "error": "unknown endpoint: GET /nope" })));
    assert_eq!(test.get_json(&api).await, (404, json!({ "error": "unknown endpoint: GET /" })));
}

#[tokio::test]
async fn generate_edit_history_and_images() {
    for require_session in [false, true] {
        let test = TestServer::start(require_session).await;
        let api = format!("{BASE}/api");
        let (upstream, seen) = fake_upstream().await;

        // The seeded profile has no key yet.
        assert_eq!(test.post_json(&format!("{api}/generate"), json!({ "prompt": "x" })).await, (400, json!({ "error": "This profile has no API Key yet" })));
        assert_eq!(test.post_json(&format!("{api}/generate"), json!({ "prompt": "  " })).await, (400, json!({ "error": "Prompt cannot be empty" })));

        let (_, saved) = test.post_json(&format!("{api}/profiles"), json!({ "id": "p1", "name": "Fake", "baseUrl": format!("{upstream}/v1"), "model": "img-1", "apiKey": "sk-test-key-123" })).await;
        assert_eq!(saved["profile"]["id"], "p1");

        // Generation (JSON body upstream).
        let (status, body) = test
            .post_json(&format!("{api}/generate"), json!({ "profileId": "p1", "prompt": " a fox ", "size": "1000x700", "n": 2, "quality": "low", "background": "transparent", "format": "webp" }))
            .await;
        assert_eq!(status, 200, "{body}");
        let task = &body["task"];
        assert_eq!(task["status"], "succeeded");
        assert_eq!(task["prompt"], "a fox");
        assert_eq!(task["model"], "img-1");
        assert_eq!(task["revisedPrompt"], "revised 1");
        assert_eq!(task["params"], json!({ "size": "1008x704", "quality": "low", "n": 2, "background": "transparent", "format": "webp", "references": 0 }));
        let keys: Vec<&String> = task.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["id", "createdAt", "profileId", "profileName", "model", "prompt", "revisedPrompt", "params", "status", "images", "durationMs"]);
        let images = task["images"].as_array().unwrap();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0]["mime"], "image/png");
        assert_eq!(images[0]["bytes"], PNG.len());
        let url = images[0]["url"].as_str().unwrap().to_string();
        assert!(url.starts_with(&format!("{api}/image/")) && url.ends_with(".png"));
        {
            let seen = seen.lock().unwrap();
            let (auth, sent) = &seen.generations[0];
            assert_eq!(auth, "Bearer sk-test-key-123");
            assert_eq!(sent, &json!({ "model": "img-1", "prompt": "a fox", "n": 2, "size": "1008x704", "quality": "low", "background": "transparent", "output_format": "webp" }));
        }

        let image = test.request(Method::GET, &url).send().await.unwrap();
        assert_eq!(image.status(), 200);
        assert_eq!(image.headers()["content-type"], "image/png");
        assert_eq!(image.headers()["cache-control"], "public, max-age=31536000, immutable");
        assert_eq!(&image.bytes().await.unwrap()[..], PNG);
        let head = test.request(Method::HEAD, &url).send().await.unwrap();
        assert_eq!(head.status(), 200);
        assert_eq!(head.headers()["content-length"], PNG.len().to_string().as_str());
        assert_eq!(test.get_json(&format!("{api}/image/{}.png", "0".repeat(64))).await, (404, json!({ "error": "image not found" })));
        assert_eq!(test.get_json(&format!("{api}/image/..%2Fprofiles.json")).await.0, 404);

        // Edit (multipart upstream, result downloaded from a URL).
        let reference = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(PNG));
        let (status, edited) = test.post_json(&format!("{api}/generate"), json!({ "prompt": "edit it", "profileId": "p1", "references": [reference, 5] })).await;
        assert_eq!(status, 200, "{edited}");
        assert_eq!(edited["task"]["status"], "succeeded");
        assert_eq!(edited["task"]["params"]["references"], 1);
        // Both results (object URL and bare URL) are the same image: one file.
        let edited_images = edited["task"]["images"].as_array().unwrap();
        assert_eq!(edited_images.len(), 2);
        assert_eq!(edited_images[0]["url"], url.as_str());
        assert!(edited["task"].get("revisedPrompt").is_none());
        {
            let seen = seen.lock().unwrap();
            let fields = &seen.edits[0];
            let names: Vec<&str> = fields.iter().map(|f| f.0.as_str()).collect();
            assert_eq!(names, ["model", "prompt", "n", "quality", "output_format", "image[]"]);
            let file = fields.last().unwrap();
            assert_eq!((file.1.as_deref(), file.2.as_deref(), file.3), (Some("reference-1.png"), Some("image/png"), PNG.len()));
        }

        // Upstream errors surface and are recorded.
        let (status, failed) = test.post_json(&format!("{api}/generate"), json!({ "prompt": "PLEASE_FAIL", "profileId": "p1" })).await;
        assert_eq!(status, 502);
        assert_eq!(failed["error"], "upstream exploded");
        assert_eq!(failed["task"]["error"], "upstream exploded");

        let (status, history) = test.get_json(&format!("{api}/history?limit=2")).await;
        assert_eq!(status, 200);
        let tasks = history["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0]["status"], "failed");
        let (_, all) = test.get_json(&format!("{api}/history")).await;
        let all = all["tasks"].as_array().unwrap().clone();
        assert_eq!(all.len(), 3);
        assert_eq!(all[2]["images"][0]["url"], url.as_str());

        let first_id = all[0]["id"].as_str().unwrap();
        assert_eq!(test.delete_json(&format!("{api}/history/{first_id}")).await, (200, json!({ "ok": true })));
        assert_eq!(test.delete_json(&format!("{api}/history/{first_id}")).await, (404, json!({ "ok": false })));
        let (status, cleared) = test.delete_json(&format!("{api}/history")).await;
        assert_eq!(status, 200);
        assert_eq!(cleared["ok"], true);
        assert_eq!(cleared["pruned"], 1);
        assert_eq!(test.get_json(&url).await.0, 404);

        // Profile connectivity test.
        let (status, tested) = test.post_json(&format!("{api}/test"), json!({ "profileId": "p1" })).await;
        assert_eq!(status, 200);
        assert_eq!((tested["ok"].clone(), tested["status"].clone(), tested["detail"].clone()), (json!(true), json!(200), json!("Endpoint reachable")));
        assert!(tested["latencyMs"].is_u64());
    }
}

#[tokio::test]
async fn generate_reports_bad_result_urls() {
    let test = TestServer::start(false).await;
    let api = format!("{BASE}/api");
    let router = Router::new().route("/v1/images/generations", post(|| async { Json(json!({ "data": [{ "url": "not a url" }] })) }));
    let upstream = serve(router).await;
    test.post_json(&format!("{api}/profiles"), json!({ "id": "u", "baseUrl": format!("{upstream}/v1"), "apiKey": "k" })).await;
    let (status, body) = test.post_json(&format!("{api}/generate"), json!({ "prompt": "x", "profileId": "u" })).await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["task"]["status"], "failed");
    assert!(body["error"].as_str().is_some_and(|e| !e.is_empty()));

    let empty = Router::new().route("/v1/images/generations", post(|| async { Json(json!({ "data": [] })) }));
    let upstream = serve(empty).await;
    test.post_json(&format!("{api}/profiles"), json!({ "id": "u", "baseUrl": format!("{upstream}/v1") })).await;
    let (status, body) = test.post_json(&format!("{api}/generate"), json!({ "prompt": "x", "profileId": "u" })).await;
    assert_eq!((status, body["error"].clone()), (502, json!("upstream returned no images")));

    let text = Router::new().route("/v1/images/generations", post(|| async { "<html>oops</html>" }));
    let upstream = serve(text).await;
    test.post_json(&format!("{api}/profiles"), json!({ "id": "u", "baseUrl": format!("{upstream}/v1") })).await;
    let (_, body) = test.post_json(&format!("{api}/generate"), json!({ "prompt": "x", "profileId": "u" })).await;
    assert_eq!(body["error"], "upstream returned non-JSON (200): <html>oops</html>");
}

#[tokio::test]
async fn inbox_and_me() {
    let test = TestServer::start(false).await;
    let api = format!("{BASE}/api");
    assert_eq!(test.get_json(&format!("{api}/inbox")).await, (200, json!({ "items": [] })));
    std::fs::write(
        test.paths.inbox_file(),
        json!([{ "id": "a", "createdAt": 100, "image": "x.png" }, { "id": "b", "createdAt": 200, "image": "y.png" }]).to_string(),
    )
    .unwrap();
    let (_, all) = test.get_json(&format!("{api}/inbox")).await;
    assert_eq!(all["items"].as_array().unwrap().len(), 2);
    let (_, newer) = test.get_json(&format!("{api}/inbox?since=150")).await;
    assert_eq!(newer["items"], json!([{ "id": "b", "createdAt": 200, "image": "y.png" }]));

    let (status, me) = test.get_json(&format!("{api}/me")).await;
    assert_eq!(status, 200);
    assert!(me["name"].is_string());
}
