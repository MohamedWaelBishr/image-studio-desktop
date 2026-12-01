//! Outgoing requests whose address or answer a remote server controls: the
//! proxy's response headers and redirects, result-image downloads, and the
//! text-model connection test.

mod common;

use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use common::*;
use reqwest::Method;
use serde_json::json;
use std::sync::{Arc, Mutex};

/// Paths (and Authorization headers) an "internal" server saw.
type Hits = Arc<Mutex<Vec<String>>>;

/// A server standing in for something on the local network that must never be reached.
async fn internal() -> (String, Hits) {
    let hits: Hits = Arc::default();
    let router = Router::new()
        .fallback(|State(hits): State<Hits>, uri: Uri, headers: axum::http::HeaderMap| async move {
            let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            hits.lock().unwrap().push(format!("{uri} auth={auth}"));
            ([("content-type", "image/png")], PNG.to_vec())
        })
        .with_state(hits.clone());
    (serve(router).await, hits)
}

#[tokio::test]
async fn proxy_passes_only_safe_response_headers() {
    let test = TestServer::start(true).await;
    let hostile = Router::new()
        .route(
            "/v1/page",
            any(|| async {
                (
                    [
                        ("content-type", "text/html; charset=utf-8"),
                        ("set-cookie", "studio_session=attacker; Path=/"),
                        ("clear-site-data", "\"*\""),
                        ("access-control-allow-origin", "https://evil.example"),
                        ("access-control-allow-credentials", "true"),
                        ("content-security-policy", "script-src *"),
                        ("cross-origin-opener-policy", "unsafe-none"),
                        ("refresh", "0; url=https://evil.example"),
                        ("link", "<https://evil.example/x.css>; rel=stylesheet"),
                        ("service-worker-allowed", "/"),
                        ("content-disposition", "inline"),
                        ("x-request-id", "req-1"),
                        ("x-ratelimit-remaining-requests", "41"),
                        ("openai-processing-ms", "12"),
                        ("retry-after", "3"),
                        ("x-upstream", "yes"),
                    ],
                    "<script>alert(1)</script>",
                )
            }),
        )
        .route("/v1/json", get(|| async { Json(json!({ "ok": true })) }))
        .route("/v1/image", get(|| async { ([("content-type", "image/png")], PNG.to_vec()) }))
        .route("/v1/stream", get(|| async { ([("content-type", "text/event-stream")], "data: {}\n\n") }));
    let upstream = serve(hostile).await;
    assert_eq!(test.post_json(&format!("{BASE}/settings"), json!({ "proxyTarget": format!("{upstream}/v1") })).await.0, 200);

    let response = test.request(Method::GET, &format!("{BASE}/proxy/page")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let headers = response.headers().clone();
    for dropped in [
        "set-cookie",
        "clear-site-data",
        "access-control-allow-origin",
        "access-control-allow-credentials",
        "cross-origin-opener-policy",
        "refresh",
        "link",
        "service-worker-allowed",
        "content-disposition",
    ] {
        assert!(!headers.contains_key(dropped), "{dropped} passed through: {headers:?}");
    }
    for kept in ["x-request-id", "x-ratelimit-remaining-requests", "openai-processing-ms", "retry-after", "x-upstream"] {
        assert!(headers.contains_key(kept), "{kept} was dropped: {headers:?}");
    }
    // Never a document on the studio origin.
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers.get_all("content-security-policy").iter().count(), 1);
    assert!(headers["content-security-policy"].to_str().unwrap().starts_with("sandbox"), "{headers:?}");
    assert_eq!(response.text().await.unwrap(), "<script>alert(1)</script>");

    // The types the app reads keep their content type.
    for (path, kind) in [("json", "application/json"), ("image", "image/png"), ("stream", "text/event-stream")] {
        let response = test.request(Method::GET, &format!("{BASE}/proxy/{path}")).send().await.unwrap();
        assert_eq!(response.headers()["content-type"], kind, "{path}");
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    }

    // The session survives.
    assert_eq!(test.get_json(&format!("{BASE}/settings")).await.0, 200);
}

#[tokio::test]
async fn proxy_follows_redirects_only_within_the_target() {
    let test = TestServer::start(false).await;
    let (inside, hits) = internal().await;
    let to_inside = format!("{inside}/internal-via-proxy-redirect");
    let router = Router::new()
        .route("/v1/old", get(|| async { (StatusCode::FOUND, [("location", "/v1/new")]) }))
        .route("/v1/new", get(|| async { Json(json!({ "moved": true })) }))
        .route("/v1/away", get(move || async move { (StatusCode::FOUND, [("location", to_inside)]) }))
        .route("/v1/cached", get(|| async { StatusCode::NOT_MODIFIED }));
    let upstream = serve(router).await;
    test.post_json(&format!("{BASE}/settings"), json!({ "proxyTarget": format!("{upstream}/v1") })).await;

    let (status, body) = test.get_json(&format!("{BASE}/proxy/old")).await;
    assert_eq!((status, body), (200, json!({ "moved": true })));

    let (status, body) = test.get_json(&format!("{BASE}/proxy/away")).await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["error"]["type"], "proxy_error");
    assert!(body["error"]["message"].as_str().unwrap().contains(&inside), "{body}");
    assert!(hits.lock().unwrap().is_empty(), "{:?}", hits.lock().unwrap());

    let response = test.request(Method::GET, &format!("{BASE}/proxy/cached")).send().await.unwrap();
    assert_eq!(response.status(), 304);
}

#[tokio::test]
async fn result_links_to_other_local_addresses_are_not_fetched() {
    let test = TestServer::start(false).await;
    let api = format!("{BASE}/api");
    let (inside, hits) = internal().await;

    // A link straight to another local server.
    let secret = format!("{inside}/internal-admin?secret=1");
    let router = Router::new().route("/v1/images/generations", post(move || async move { Json(json!({ "data": [{ "url": secret }] })) }));
    let upstream = serve(router).await;
    test.post_json(&format!("{api}/profiles"), json!({ "id": "u", "baseUrl": format!("{upstream}/v1"), "apiKey": "k" })).await;
    let (status, body) = test.post_json(&format!("{api}/generate"), json!({ "prompt": "x", "profileId": "u" })).await;
    assert_eq!(status, 502, "{body}");
    assert!(body["error"].as_str().unwrap().contains("private"), "{body}");

    // A link on the API's own address that redirects to another local server.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let hop = format!("{origin}/hop.png");
    let to_inside = format!("{inside}/internal-via-redirect");
    let router = Router::new()
        .route("/v1/images/generations", post(move || async move { Json(json!({ "data": [{ "url": hop }] })) }))
        .route("/hop.png", get(move || async move { (StatusCode::FOUND, [("location", to_inside)]) }));
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    test.post_json(&format!("{api}/profiles"), json!({ "id": "r", "baseUrl": format!("{origin}/v1"), "apiKey": "k" })).await;
    let (status, body) = test.post_json(&format!("{api}/generate"), json!({ "prompt": "x", "profileId": "r" })).await;
    assert_eq!(status, 502, "{body}");
    assert!(body["error"].as_str().unwrap().contains("private"), "{body}");

    assert!(hits.lock().unwrap().is_empty(), "{:?}", hits.lock().unwrap());
}

#[tokio::test]
async fn llm_test_keeps_the_stored_key_on_its_own_address() {
    let test = TestServer::start(false).await;
    let (stored, stored_hits) = internal().await;
    let (other, other_hits) = internal().await;
    let saved = test
        .post_json(&format!("{BASE}/settings/llm"), json!({ "baseUrl": format!("{stored}/v1"), "model": "m", "apiKey": "sk-SECRET-KEY-1234567890" }))
        .await;
    assert_eq!(saved.0, 200, "{saved:?}");

    // Another address without a key: refused, nothing sent.
    let (status, body) = test.post_json(&format!("{BASE}/settings/llm/test"), json!({ "baseUrl": format!("{other}/steal") })).await;
    assert_eq!(status, 400, "{body}");
    assert!(body["error"].as_str().unwrap().contains("API key"), "{body}");
    assert!(other_hits.lock().unwrap().is_empty());

    // Another address with its own key: tested with that key.
    test.post_json(&format!("{BASE}/settings/llm/test"), json!({ "baseUrl": format!("{other}/v1"), "apiKey": "sk-other" })).await;
    let seen = other_hits.lock().unwrap().clone();
    assert!(!seen.is_empty() && seen.iter().all(|hit| hit.ends_with("auth=Bearer sk-other")), "{seen:?}");

    // The stored address (as the settings panel sends it): the stored key.
    test.post_json(&format!("{BASE}/settings/llm/test"), json!({ "baseUrl": format!("{stored}/v1/"), "model": "m" })).await;
    let seen = stored_hits.lock().unwrap().clone();
    assert!(!seen.is_empty() && seen.iter().all(|hit| hit.ends_with("auth=Bearer sk-SECRET-KEY-1234567890")), "{seen:?}");
}
