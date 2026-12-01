//! `/proxy`: forwarding to a fake upstream and the error JSON.

mod common;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method as AxumMethod, StatusCode, Uri};
use axum::response::IntoResponse;
use axum::Router;
use common::*;
use reqwest::Method;
use serde_json::{json, Value};

/// Echo the request back as JSON.
async fn echo(method: AxumMethod, uri: Uri, headers: HeaderMap, body: Bytes) -> impl IntoResponse {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    let reply = json!({
        "method": method.as_str(),
        "path": uri.to_string(),
        "authorization": header("authorization"),
        "contentType": header("content-type"),
        "cookie": header("cookie"),
        "origin": header("origin"),
        "referer": header("referer"),
        "contentLength": header("content-length"),
        "body": String::from_utf8_lossy(&body),
    });
    let status = if uri.path().ends_with("/teapot") { StatusCode::IM_A_TEAPOT } else { StatusCode::OK };
    (status, [("x-upstream", "yes"), ("content-type", "application/json")], reply.to_string())
}

#[tokio::test]
async fn proxy_forwards_to_the_target() {
    for require_session in [false, true] {
        let test = TestServer::start(require_session).await;
        let proxy = format!("{BASE}/proxy");

        let (status, body) = test.get_json(&format!("{proxy}/models")).await;
        assert_eq!(status, 400);
        assert_eq!(body["error"]["type"], "proxy_error");
        assert_eq!(body["error"]["hint"], "dsh-gpt-image-playground/settings");
        assert!(body["error"]["message"].as_str().unwrap().starts_with("No proxy target set"));

        let upstream = serve(Router::new().fallback(echo).layer(axum::extract::DefaultBodyLimit::disable())).await;
        let target = format!("{upstream}/v1");
        assert_eq!(test.post_json(&format!("{BASE}/settings"), json!({ "proxyTarget": target })).await.0, 200);

        let payload = json!({ "prompt": "hello", "n": 2 }).to_string();
        let mut request = test
            .request(Method::POST, &format!("{proxy}/images/generations?x=1"))
            .header("content-type", "application/json")
            .header("authorization", "Bearer sk-proxy")
            .header("origin", "http://evil.test")
            .header("referer", "http://evil.test/page")
            .body(payload.clone());
        if test.cookie.is_none() {
            request = request.header("cookie", "other=1; studio_session=secret");
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["x-upstream"], "yes");
        let forwarded: Value = response.json().await.unwrap();
        assert_eq!(forwarded["method"], "POST");
        assert_eq!(forwarded["path"], "/v1/images/generations?x=1");
        assert_eq!(forwarded["authorization"], "Bearer sk-proxy");
        assert_eq!(forwarded["contentType"], "application/json");
        assert_eq!(forwarded["body"], payload);
        assert_eq!(forwarded["contentLength"], payload.len().to_string());
        assert_eq!(forwarded["origin"], Value::Null);
        assert_eq!(forwarded["referer"], Value::Null);
        // The session cookie never leaves this computer.
        let cookie = forwarded["cookie"].as_str().unwrap_or("");
        assert!(!cookie.contains("studio_session"), "{cookie}");

        // Status codes pass through, GETs have no body, encoded paths are decoded.
        let response = test.request(Method::GET, &format!("{proxy}/a%20b/teapot")).send().await.unwrap();
        assert_eq!(response.status(), 418);
        let forwarded: Value = response.json().await.unwrap();
        assert_eq!(forwarded["method"], "GET");
        assert_eq!(forwarded["path"], "/v1/a%20b/teapot");
        assert_eq!(forwarded["body"], "");

        // A large streamed body arrives intact.
        let big = "x".repeat(3 * 1024 * 1024);
        let response = test.request(Method::PUT, &format!("{proxy}/upload")).body(big.clone()).send().await.unwrap();
        let forwarded: Value = response.json().await.unwrap();
        assert_eq!(forwarded["body"].as_str().map(str::len), Some(big.len()));

        // Unreachable target: 502 with the upstream address.
        let dead = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let dead_target = format!("http://{dead}/v1");
        test.post_json(&format!("{BASE}/settings"), json!({ "proxyTarget": dead_target })).await;
        let (status, body) = test.get_json(&format!("{proxy}/models?y=2")).await;
        assert_eq!(status, 502);
        assert_eq!(body["error"]["type"], "proxy_error");
        assert!(body["error"]["message"].as_str().unwrap().starts_with("Proxy failed: "), "{body}");
        assert_eq!(body["error"]["upstream"], format!("{dead_target}/models?y=2"));
    }
}
