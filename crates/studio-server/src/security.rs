//! Request gatekeeping: the Host check (blocks DNS rebinding), the one-time
//! launch link that sets the session cookie, and the session check itself.
//! See "Security model" in docs/ARCHITECTURE.md.

use crate::http_util::{error, query_param};
use crate::js::constant_time_eq;
use crate::state::AppState;
use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use std::collections::HashSet;
use std::sync::Mutex;
use studio_core::routes;
use studio_core::util::random_hex;

/// Name of the session cookie.
pub const SESSION_COOKIE: &str = "studio_session";

/// Path of the one-time launch link.
pub const LAUNCH_PATH: &str = "/__launch";

/// Unused launch tokens. Each works once.
#[derive(Default)]
pub struct LaunchTokens {
    tokens: Mutex<HashSet<String>>,
}

impl std::fmt::Debug for LaunchTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchTokens").finish_non_exhaustive()
    }
}

impl LaunchTokens {
    /// Make a new token and remember it.
    pub fn mint(&self) -> String {
        let token = random_hex(32);
        if let Ok(mut tokens) = self.tokens.lock() {
            tokens.insert(token.clone());
        }
        token
    }

    /// True (and forget the token) when `given` is an unused token.
    pub fn consume(&self, given: &str) -> bool {
        let Ok(mut tokens) = self.tokens.lock() else { return false };
        let hit = tokens.iter().find(|token| constant_time_eq(token.as_bytes(), given.as_bytes())).cloned();
        match hit {
            Some(token) => tokens.remove(&token),
            None => false,
        }
    }
}

/// True when `Host` names this server (`127.0.0.1:<port>` or `localhost:<port>`).
/// Exactly one `Host` header is accepted, so a second one cannot hide behind the first.
pub fn host_allowed(headers: &HeaderMap, port: u16) -> bool {
    let mut hosts = headers.get_all(header::HOST).iter();
    let (Some(host), None) = (hosts.next(), hosts.next()) else { return false };
    let Ok(host) = host.to_str() else { return false };
    let host = host.trim().to_ascii_lowercase();
    host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
}

/// True when the request carries the session cookie.
pub fn has_session(headers: &HeaderMap, secret: &str) -> bool {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .any(|(name, value)| name.trim() == SESSION_COOKIE && constant_time_eq(value.trim().as_bytes(), secret.as_bytes()))
}

/// Static GETs any page load needs before the cookie exists.
fn is_static(method: &Method, path: &str) -> bool {
    if method != Method::GET && method != Method::HEAD {
        return false;
    }
    path == "/"
        || path == "/favicon.ico"
        || path == "/shell"
        || path.starts_with("/shell/")
        || path == routes::APP
        || path.starts_with(&format!("{}/", routes::APP))
}

/// Run the checks. `Some(response)` ends the request there.
pub fn check(state: &AppState, request: &Request<Body>) -> Option<Response> {
    let headers = request.headers();
    if !host_allowed(headers, state.port) {
        tracing::warn!("refused request with Host {:?}", headers.get(header::HOST));
        return Some(error(403, "forbidden host"));
    }
    let path = request.uri().path();
    if path == LAUNCH_PATH {
        return Some(launch(state, request));
    }
    if state.require_session && !is_static(request.method(), path) && !has_session(headers, &state.session_secret) {
        return Some(error(401, "This request has no Image Studio session; open the app from its window"));
    }
    None
}

/// `GET /__launch?token=…`: set the session cookie and go to the shell page.
fn launch(state: &AppState, request: &Request<Body>) -> Response {
    let token = query_param(request.uri().query(), "token").unwrap_or_default();
    let accepted = state.launch.consume(&token);
    if !accepted && !has_session(request.headers(), &state.session_secret) {
        return error(403, "This launch link was already used; reopen Image Studio");
    }
    let mut response = (StatusCode::FOUND, [(header::LOCATION, HeaderValue::from_static("/"))]).into_response();
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let cookie = format!("{SESSION_COOKIE}={}; HttpOnly; SameSite=Strict; Path=/", state.session_secret);
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        let mut headers = HeaderMap::new();
        assert!(!host_allowed(&headers, 41807));
        headers.insert(header::HOST, HeaderValue::from_static("LOCALHOST:41807"));
        assert!(host_allowed(&headers, 41807));
        headers.insert(header::HOST, HeaderValue::from_static("evil.test:41807"));
        assert!(!host_allowed(&headers, 41807));
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1"));
        assert!(!host_allowed(&headers, 41807));
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:41807"));
        headers.append(header::HOST, HeaderValue::from_static("evil.test"));
        assert!(!host_allowed(&headers, 41807));
    }

    #[test]
    fn cookies_and_tokens() {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_static("a=1; studio_session=s3cret"));
        assert!(has_session(&headers, "s3cret"));
        assert!(!has_session(&headers, "other"));
        let tokens = LaunchTokens::default();
        let token = tokens.mint();
        assert!(!tokens.consume("nope"));
        assert!(tokens.consume(&token));
        assert!(!tokens.consume(&token));
    }
}
