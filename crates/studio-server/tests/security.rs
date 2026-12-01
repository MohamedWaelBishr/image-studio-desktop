//! Host check, launch link and session cookie.

mod common;

use common::*;
use reqwest::{Method, StatusCode};

#[tokio::test]
async fn host_header_must_name_this_server() {
    for require_session in [false, true] {
        let test = TestServer::start(require_session).await;
        let port = test.addr().port();
        let evil = format!("GET {BASE}/app/index.html HTTP/1.1\r\nHost: evil.test:{port}\r\nConnection: close\r\n\r\n");
        assert_eq!(raw_status(test.addr(), &evil).await, 403);
        let wrong_port = format!("GET {BASE}/app/index.html HTTP/1.1\r\nHost: 127.0.0.1:1\r\nConnection: close\r\n\r\n");
        assert_eq!(raw_status(test.addr(), &wrong_port).await, 403);
        let localhost = format!("GET {BASE}/app/index.html HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n");
        assert_eq!(raw_status(test.addr(), &localhost).await, 200);
        let ip = format!("GET {BASE}/app/index.html HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        assert_eq!(raw_status(test.addr(), &ip).await, 200);
        // The launch link is checked too.
        let launch = "GET /__launch?token=x HTTP/1.1\r\nHost: evil.test\r\nConnection: close\r\n\r\n";
        assert_eq!(raw_status(test.addr(), launch).await, 403);
    }
}

#[tokio::test]
async fn launch_link_sets_the_cookie_once() {
    let test = TestServer::start(false).await;
    // Even with the cookie check off, the launch link works (and only once).
    let client = client();
    let first = client.get(&test.server.launch_url).send().await.unwrap();
    assert_eq!(first.status(), StatusCode::FOUND);
    assert_eq!(first.headers()["location"], "/");
    let set_cookie = first.headers()["set-cookie"].to_str().unwrap().to_string();
    assert!(set_cookie.starts_with("studio_session="), "{set_cookie}");
    for part in ["HttpOnly", "SameSite=Strict", "Path=/"] {
        assert!(set_cookie.contains(part), "{set_cookie}");
    }
    let again = client.get(&test.server.launch_url).send().await.unwrap();
    assert_eq!(again.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn session_cookie_guards_everything_but_static_files() {
    let test = TestServer::start(true).await;
    let cookie = test.cookie.clone().unwrap();
    let anonymous = client();

    // Static files load before the cookie exists.
    let app = anonymous.get(test.url(&format!("{BASE}/app/index.html"))).send().await.unwrap();
    assert_eq!(app.status(), StatusCode::OK);
    let head = anonymous.head(test.url(&format!("{BASE}/app/"))).send().await.unwrap();
    assert_eq!(head.status(), StatusCode::OK);

    // Everything else needs it.
    for path in ["/api/profiles", "/settings", "/settings/llm", "/codex/v1/models", "/dsh-llm/v1/models", "/proxy/models"] {
        let response = anonymous.get(test.url(&format!("{BASE}{path}"))).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    let posted = anonymous
        .post(test.url(&format!("{BASE}/app/index.html")))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(posted.status(), StatusCode::UNAUTHORIZED);
    let wrong = anonymous.get(test.url(&format!("{BASE}/api/profiles"))).header("cookie", "studio_session=nope").send().await.unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

    // With the cookie the API answers.
    let (status, body) = test.get_json(&format!("{BASE}/api/profiles")).await;
    assert_eq!(status, 200);
    assert_eq!(body["profiles"][0]["id"], "default-openai");

    // A used launch link is refused, unless the browser already has a session.
    let reused = anonymous.get(&test.server.launch_url).send().await.unwrap();
    assert_eq!(reused.status(), StatusCode::FORBIDDEN);
    let reused_with_cookie = anonymous.get(&test.server.launch_url).header("cookie", &cookie).send().await.unwrap();
    assert_eq!(reused_with_cookie.status(), StatusCode::FOUND);

    // A fresh link sets the same session.
    let fresh = anonymous.get(test.server.new_launch_url()).send().await.unwrap();
    assert_eq!(fresh.status(), StatusCode::FOUND);
    assert_eq!(session_cookie(fresh.headers()).as_deref(), Some(cookie.as_str()));
    let bad = anonymous.get(test.url("/__launch?token=0000")).send().await.unwrap();
    assert_eq!(bad.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn no_session_mode_skips_only_the_cookie() {
    let test = TestServer::start(false).await;
    let (status, _) = test.get_json(&format!("{BASE}/api/profiles")).await;
    assert_eq!(status, 200);
    let response = test.request(Method::GET, "/nowhere").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn shutdown_stops_the_server() {
    let test = TestServer::start(false).await;
    let url = test.url(&format!("{BASE}/api/me"));
    assert!(test.client.get(&url).send().await.is_ok());
    test.server.shutdown.cancel();
    let mut stopped = false;
    for _ in 0..50 {
        if client().get(&url).send().await.is_err() {
            stopped = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(stopped, "server still answers after shutdown");
}
