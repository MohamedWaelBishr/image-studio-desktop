//! Test harness: starts the real server on port 0 with temporary folders.
#![allow(dead_code)]

use reqwest::header::{HeaderMap, COOKIE, SET_COOKIE};
use reqwest::{Method, StatusCode};
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::Arc;
use studio_core::llm::Llm;
use studio_core::Paths;
use studio_server::{RunningServer, ServerConfig};

pub const BASE: &str = "/plugins/dsh-gpt-image-playground";

/// A 1×1 PNG.
pub const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06,
    0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00,
    0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

pub struct TestServer {
    pub server: RunningServer,
    pub dir: tempfile::TempDir,
    pub paths: Paths,
    pub client: reqwest::Client,
    /// `studio_session=…` once the launch link was opened.
    pub cookie: Option<String>,
}

pub fn client() -> reqwest::Client {
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().expect("client")
}

impl TestServer {
    /// Start a server; with `require_session`, open the launch link and keep the cookie.
    pub async fn start(require_session: bool) -> Self {
        Self::start_inner(require_session, None).await
    }

    pub async fn start_with_llm(require_session: bool, llm: Arc<dyn Llm>) -> Self {
        Self::start_inner(require_session, Some(llm)).await
    }

    async fn start_inner(require_session: bool, llm: Option<Arc<dyn Llm>>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        let config = ServerConfig { paths: paths.clone(), port: 0, version: "9.9.9-test".into(), require_session };
        let server = match llm {
            Some(llm) => studio_server::start_with_llm(config, llm).await,
            None => studio_server::start(config).await,
        }
        .expect("server starts");
        let client = client();
        let mut test = Self { server, dir, paths, client, cookie: None };
        if require_session {
            let response = test.client.get(&test.server.launch_url).send().await.expect("launch");
            assert_eq!(response.status(), StatusCode::FOUND);
            test.cookie = Some(session_cookie(response.headers()).expect("cookie"));
        }
        test
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.server.origin)
    }

    pub fn addr(&self) -> SocketAddr {
        self.server.addr
    }

    /// A request with the session cookie (when there is one).
    pub fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let builder = self.client.request(method, self.url(path));
        match &self.cookie {
            Some(cookie) => builder.header(COOKIE, cookie),
            None => builder,
        }
    }

    pub async fn get_json(&self, path: &str) -> (u16, Value) {
        send_json(self.request(Method::GET, path)).await
    }

    pub async fn post_json(&self, path: &str, body: Value) -> (u16, Value) {
        send_json(self.request(Method::POST, path).header("content-type", "application/json").body(body.to_string())).await
    }

    pub async fn delete_json(&self, path: &str) -> (u16, Value) {
        send_json(self.request(Method::DELETE, path)).await
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.server.shutdown.cancel();
    }
}

/// `studio_session=<value>` from a `Set-Cookie` header.
pub fn session_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("studio_session="))
        .and_then(|v| v.split(';').next())
        .map(str::to_string)
}

pub async fn send_json(builder: reqwest::RequestBuilder) -> (u16, Value) {
    let response = builder.send().await.expect("request");
    let status = response.status().as_u16();
    let text = response.text().await.expect("body");
    let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, value)
}

/// Serve `router` on 127.0.0.1:0 and return its base URL (`http://127.0.0.1:N`).
pub async fn serve(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

/// Send raw HTTP/1.1 text and return the status code (for Host header tests).
pub async fn raw_status(addr: SocketAddr, request: &str) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut buffer = Vec::new();
    let _ = stream.read_to_end(&mut buffer).await;
    let text = String::from_utf8_lossy(&buffer);
    text.split_whitespace().nth(1).and_then(|code| code.parse().ok()).unwrap_or(0)
}
