//! Outgoing requests whose address a remote server chooses.
//!
//! The image API the user configured is trusted to be reached, not to steer
//! the server elsewhere. So:
//!
//! - [`api_client`] (the proxy and `/api/generate`) follows a redirect only to
//!   the same host as the request it started with (plus an http → https
//!   upgrade); any other redirect comes back as the 3xx answer itself.
//! - [`download_result`] fetches the `data[].url` links an image API returns
//!   the way the URL importer fetches pages: every hop is resolved first,
//!   local and private addresses are refused (except on the API's own
//!   address, which the user chose), the request is pinned to the checked
//!   addresses, redirects are re-checked hop by hop, and the body is capped.

use crate::http_util::reqwest_message;
use futures::StreamExt;
use reqwest::header::{CONTENT_LENGTH, LOCATION};
use reqwest::Url;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use studio_core::StudioError;
use studio_media::importer::is_private_ip;

/// Largest result image the server downloads.
pub const MAX_RESULT_BYTES: u64 = 64 * 1024 * 1024;
/// Redirects followed for one result link.
const MAX_REDIRECTS: usize = 4;
/// Redirects followed by [`api_client`] (reqwest's default).
const MAX_API_REDIRECTS: usize = 10;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// True when a redirect from `from` to `to` stays on the same service: same
/// host, and the same scheme and port or an upgrade to https on its default port.
pub fn same_service(from: &Url, to: &Url) -> bool {
    if from.host_str().map(str::to_ascii_lowercase) != to.host_str().map(str::to_ascii_lowercase) {
        return false;
    }
    let same = from.scheme() == to.scheme() && from.port_or_known_default() == to.port_or_known_default();
    let upgrade = from.scheme() == "http" && to.scheme() == "https" && to.port_or_known_default() == Some(443);
    same || upgrade
}

/// Same scheme, host and port.
fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str().map(str::to_ascii_lowercase) == b.host_str().map(str::to_ascii_lowercase)
        && a.port_or_known_default() == b.port_or_known_default()
}

/// The client for requests to the user's image API (proxy, generations,
/// edits): redirects are followed only within the same service.
pub fn api_client() -> reqwest::Result<reqwest::Client> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() > MAX_API_REDIRECTS {
            return attempt.error("too many redirects");
        }
        let follow = attempt.previous().first().is_some_and(|first| same_service(first, attempt.url()));
        if follow {
            attempt.follow()
        } else {
            attempt.stop()
        }
    });
    reqwest::Client::builder().redirect(policy).build()
}

/// `scheme://host[:port]` of `url` (no path, query or credentials).
pub fn origin_of(url: &Url) -> String {
    url.origin().ascii_serialization()
}

/// A domain and the checked addresses its request must connect to.
type Pin = (String, Vec<SocketAddr>);

fn private_link(url: &Url) -> StudioError {
    StudioError::new(format!(
        "The image API returned a result link to a local or private network address ({}), which Image Studio does not download",
        origin_of(url)
    ))
}

/// Check where `url` may connect. Links on `trusted` (the API's own origin)
/// may be local; every other link must resolve to public addresses only.
async fn check_link(url: &Url, trusted: Option<&Url>) -> Result<Option<Pin>, StudioError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(StudioError::new(format!("result image link is not an http(s) address: {}", origin_of(url))));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(StudioError::new("result image link must not contain credentials"));
    }
    let allow_private = trusted.is_some_and(|trusted| same_origin(trusted, url));
    let port = url.port_or_known_default().unwrap_or(80);
    let host = url.host_str().unwrap_or("");
    let literal = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    if let Ok(ip) = literal.parse::<IpAddr>() {
        if !allow_private && is_private_ip(ip) {
            return Err(private_link(url));
        }
        return Ok(None);
    }
    let addresses: Vec<SocketAddr> = match tokio::net::lookup_host((host, port)).await {
        Ok(found) => found.collect(),
        Err(error) => {
            tracing::debug!("result download: cannot resolve {host}: {error}");
            Vec::new()
        }
    };
    if addresses.is_empty() {
        return Err(StudioError::new(format!("Cannot find {host}")));
    }
    if !allow_private && addresses.iter().any(|address| is_private_ip(address.ip())) {
        return Err(private_link(url));
    }
    Ok(Some((host.to_owned(), addresses)))
}

/// Answers only the pinned name, with the checked addresses (fails closed).
#[derive(Debug)]
struct PinnedDns(Option<Pin>);

impl reqwest::dns::Resolve for PinnedDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let answer: Result<reqwest::dns::Addrs, Box<dyn std::error::Error + Send + Sync>> = match &self.0 {
            Some((domain, addresses)) if name.as_str().eq_ignore_ascii_case(domain) => Ok(Box::new(addresses.clone().into_iter())),
            _ => Err(format!("{} was not checked before the request", name.as_str()).into()),
        };
        Box::pin(std::future::ready(answer))
    }
}

/// One GET that follows no redirect, uses no proxy and connects only to `pin`.
async fn fetch_once(url: &Url, pin: Option<Pin>) -> Result<reqwest::Response, StudioError> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .dns_resolver(std::sync::Arc::new(PinnedDns(pin)))
        .build()
        .map_err(|error| StudioError::new(error.to_string()))?;
    client.get(url.clone()).send().await.map_err(|error| StudioError::new(reqwest_message(&error)))
}

fn too_large(limit: u64) -> StudioError {
    StudioError::new(format!("The result image is larger than {} MB", limit / (1024 * 1024)))
}

/// The body, refusing more than `limit` bytes.
async fn read_capped(response: reqwest::Response, limit: u64) -> Result<Vec<u8>, StudioError> {
    let declared = response.headers().get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
    if declared.is_some_and(|length| length > limit) {
        return Err(too_large(limit));
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| StudioError::new(reqwest_message(&error)))?;
        if (body.len() + chunk.len()) as u64 > limit {
            return Err(too_large(limit));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Download a result image link an image API returned. `trusted` is the
/// API's own endpoint: links on its origin may be local addresses.
pub async fn download_result(raw: &str, trusted: Option<&Url>) -> Result<Vec<u8>, StudioError> {
    download_with(raw, trusted, MAX_RESULT_BYTES).await
}

async fn download_with(raw: &str, trusted: Option<&Url>, limit: u64) -> Result<Vec<u8>, StudioError> {
    let mut url = Url::parse(raw.trim()).map_err(|_| StudioError::new(format!("result image link is not a valid address: {}", crate::js::clip(raw, 200))))?;
    let mut hops = 0;
    loop {
        let pin = check_link(&url, trusted).await?;
        let response = fetch_once(&url, pin).await?;
        let status = response.status();
        let location = response.headers().get(LOCATION).map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned());
        match location.filter(|location| !location.is_empty()) {
            Some(location) if status.is_redirection() => {
                if hops >= MAX_REDIRECTS {
                    return Err(StudioError::new("failed to download result image (too many redirects)"));
                }
                url = url.join(&location).map_err(|_| StudioError::new("failed to download result image (invalid redirect)"))?;
                hops += 1;
            }
            _ => {
                if !status.is_success() {
                    return Err(StudioError::new(format!("failed to download result image ({})", status.as_u16())));
                }
                return read_capped(response, limit).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn same_service_rules() {
        assert!(same_service(&url("https://api.x.com/v1/a"), &url("https://API.x.com/v2/b")));
        assert!(same_service(&url("http://api.x.com/v1"), &url("https://api.x.com/v1")));
        assert!(same_service(&url("http://127.0.0.1:8000/a"), &url("http://127.0.0.1:8000/b")));
        assert!(!same_service(&url("http://127.0.0.1:8000/a"), &url("http://127.0.0.1:8001/a")));
        assert!(!same_service(&url("https://api.x.com/v1"), &url("http://api.x.com/v1")));
        assert!(!same_service(&url("https://api.x.com/v1"), &url("https://cdn.x.com/v1")));
        assert!(!same_service(&url("http://api.x.com:8080/v1"), &url("https://api.x.com:8443/v1")));
    }

    #[tokio::test]
    async fn private_links_are_refused_unless_on_the_api_origin() {
        let api = url("http://127.0.0.1:8000/v1/images/generations");
        assert!(check_link(&url("http://127.0.0.1:8000/x.png"), Some(&api)).await.is_ok());
        for link in ["http://127.0.0.1:8001/x.png", "http://[::1]:8000/x", "http://10.0.0.2/x", "http://169.254.169.254/latest", "http://localhost:8000/x"] {
            let error = check_link(&url(link), Some(&api)).await.unwrap_err();
            assert!(error.message.contains("private"), "{link}: {}", error.message);
        }
        assert!(check_link(&url("http://user:pw@127.0.0.1:8000/x"), Some(&api)).await.is_err());
        assert!(check_link(&url("file:///etc/passwd"), Some(&api)).await.is_err());
        assert!(check_link(&url("http://93.184.216.34/x.png"), None).await.is_ok());
    }

    #[tokio::test]
    async fn downloads_are_capped() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new()
            .route("/big", axum::routing::get(|| async { vec![7u8; 4096] }))
            .route(
                "/chunked",
                axum::routing::get(|| async {
                    let chunks = futures::stream::iter((0..8).map(|_| Ok::<_, std::io::Error>(vec![1u8; 1024])));
                    axum::body::Body::from_stream(chunks)
                }),
            )
            .route("/small", axum::routing::get(|| async { vec![7u8; 100] }));
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let trusted = url(&format!("{origin}/v1"));
        assert_eq!(download_with(&format!("{origin}/small"), Some(&trusted), 1024).await.unwrap().len(), 100);
        for path in ["big", "chunked"] {
            let error = download_with(&format!("{origin}/{path}"), Some(&trusted), 1024).await.unwrap_err();
            assert!(error.message.contains("larger than"), "{path}: {}", error.message);
        }
    }
}
