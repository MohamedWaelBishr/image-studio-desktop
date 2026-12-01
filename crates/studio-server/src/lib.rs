//! The local HTTP host. It plays the part DeepSeek Harness played for the
//! plugin: it serves the vendored web app plus the host shell page and answers
//! every `/plugins/dsh-gpt-image-playground/*` route, on 127.0.0.1 only.
//!
//! Routing mirrors the plugin's prefix routes (`lib/index.js`): one dispatcher
//! matches the path prefix and each module matches method and sub-path itself,
//! so status codes and error texts stay identical (`unknown endpoint: GET /x`).

mod api;
mod chat_bridge;
mod codex_bridge;
mod http_util;
mod js;
mod outbound;
mod proxy;
mod security;
mod settings_routes;
mod spending;
mod state;
mod static_files;
mod store;
mod upstream;

use axum::body::Body;
use axum::extract::State;
use axum::http::Request;
use axum::response::Response;
use axum::Router;
use security::LaunchTokens;
use state::{AppState, SharedState};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;
use studio_core::llm::Llm;
use studio_core::util::random_hex;
use studio_core::{routes, CancellationToken, Paths, SettingsStore};
use tokio::sync::{Mutex, Semaphore};

pub use security::{LAUNCH_PATH, SESSION_COOKIE};

/// Default port. Fixed, because the web app's IndexedDB library is tied to the
/// page origin (`http://127.0.0.1:<port>`): a different port shows an empty library.
pub const DEFAULT_PORT: u16 = 41807;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub paths: Paths,
    pub port: u16,
    /// App version shown in settings (`pluginVersion` in the plugin's JSON).
    pub version: String,
    /// When false, the session-cookie check is skipped (headless tests only).
    pub require_session: bool,
}

/// A running server.
#[derive(Debug, Clone)]
pub struct RunningServer {
    pub addr: SocketAddr,
    /// `http://127.0.0.1:<port>`
    pub origin: String,
    /// One-time URL the window opens first: it sets the session cookie and
    /// redirects to the shell page.
    pub launch_url: String,
    /// Cancel to stop the server.
    pub shutdown: CancellationToken,
    /// Cancelled once the server has stopped: every request handler has
    /// ended, so the child processes they started have been told to stop.
    pub stopped: CancellationToken,
    launch: Arc<LaunchTokens>,
}

impl RunningServer {
    /// A fresh one-time launch URL (e.g. for a second window, or after the
    /// webview lost its cookie). Each URL works once.
    pub fn new_launch_url(&self) -> String {
        format!("{}{LAUNCH_PATH}?token={}", self.origin, self.launch.mint())
    }
}

/// Bind 127.0.0.1:`config.port` and serve until `shutdown` is cancelled.
pub async fn start(config: ServerConfig) -> anyhow::Result<RunningServer> {
    start_inner(config, None).await
}

/// Like [`start`], with a caller-supplied text model instead of the
/// OpenAI-compatible client built from settings (tests, harnesses).
pub async fn start_with_llm(config: ServerConfig, llm: Arc<dyn Llm>) -> anyhow::Result<RunningServer> {
    start_inner(config, Some(llm)).await
}

async fn start_inner(config: ServerConfig, llm: Option<Arc<dyn Llm>>) -> anyhow::Result<RunningServer> {
    let listener = tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, config.port))).await?;
    let addr = listener.local_addr()?;

    tokio::fs::create_dir_all(&config.paths.data_dir).await?;
    let settings = SettingsStore::load(config.paths.settings_file()).await;
    let current = settings.get().await;
    let http = reqwest::Client::builder().build()?;
    let api_http = outbound::api_client()?;
    let llm: Arc<dyn Llm> = match llm {
        Some(llm) => llm,
        None => Arc::new(studio_llm::OpenAiCompatLlm::new(settings.clone(), http.clone())),
    };
    let store = store::Store::new(&config.paths);
    if let Err(e) = store.init().await {
        tracing::warn!("gpt-image-playground: cannot prepare data directory: {}", e.message);
    }

    let shutdown = CancellationToken::new();
    let launch = Arc::new(LaunchTokens::default());
    let launch_token = launch.mint();
    let state: SharedState = Arc::new(AppState {
        paths: config.paths.clone(),
        settings,
        store,
        http,
        api_http,
        codex_limit: Arc::new(Semaphore::new(current.codex_concurrency())),
        upscale_limit: Arc::new(Semaphore::new(1)),
        upscaler_install: Mutex::new(None),
        spending: Mutex::new(crate::spending::Recorder::default()),
        llm,
        launch: launch.clone(),
        session_secret: random_hex(32),
        version: config.version.clone(),
        port: addr.port(),
        require_session: config.require_session,
        shutdown: shutdown.clone(),
    });

    let app = Router::new().fallback(dispatch).with_state(state.clone());
    let stop = shutdown.clone();
    let stopped = CancellationToken::new();
    let done = stopped.clone();
    tokio::spawn(async move {
        let _done = done.drop_guard();
        let served = axum::serve(listener, app).with_graceful_shutdown(async move { stop.cancelled().await }).await;
        if let Err(e) = served {
            tracing::error!("studio-server stopped: {e}");
        }
        // Wake any semaphore waiters so their requests end.
        state.codex_limit.close();
        state.upscale_limit.close();
    });

    let origin = format!("http://127.0.0.1:{}", addr.port());
    tracing::info!("gpt-image-playground: mounted {} (data: {})", routes::API, config.paths.data_dir.display());
    Ok(RunningServer { addr, launch_url: format!("{origin}{LAUNCH_PATH}?token={launch_token}"), origin, shutdown, stopped, launch })
}

/// `pathname === prefix || pathname.startsWith(prefix + '/')`.
fn under(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Every request: security checks, then the route that owns the path prefix.
async fn dispatch(State(state): State<SharedState>, request: Request<Body>) -> Response {
    let started = Instant::now();
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let response = route(state, request).await;
    tracing::debug!("{method} {path} -> {} in {} ms", response.status().as_u16(), started.elapsed().as_millis());
    response
}

async fn route(state: SharedState, request: Request<Body>) -> Response {
    if let Some(refused) = security::check(&state, &request) {
        return refused;
    }
    let path = request.uri().path().to_string();
    let method = request.method().clone();
    if path == "/" || path == "/favicon.ico" || under(&path, "/shell") {
        return static_files::serve_shell(&method, &path).await;
    }
    if under(&path, routes::APP) {
        return static_files::serve_app(&method, &path).await;
    }
    if under(&path, routes::API) {
        return api::handle(state, request).await;
    }
    if under(&path, routes::PROXY) {
        return proxy::handle(&state, request).await;
    }
    if under(&path, routes::SETTINGS) {
        return settings_routes::handle(&state, request).await;
    }
    if under(&path, routes::CODEX) {
        return codex_bridge::handle(&state, request).await;
    }
    if under(&path, routes::CHAT) {
        return chat_bridge::handle(&state, request).await;
    }
    http_util::error(404, "not found")
}
