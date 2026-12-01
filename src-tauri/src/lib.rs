//! Image Studio desktop host.
//!
//! Replaces the DeepSeek Harness side of the plugin (`lib/client.js` and the
//! host process): on launch it starts the local studio server on
//! `127.0.0.1:<port>`, then opens one window on the server's one-time launch
//! URL. The window is an ordinary web page on that origin and has **no IPC**:
//! downloads, popups and external links are all handled here in Rust through
//! the web view's own hooks.
//!
//! - Single instance: a second launch focuses the running window.
//! - Port taken: a native dialog names the port, then the app quits (the port is
//!   fixed because the web library is tied to the page origin).
//! - Downloads: saved to the Downloads folder under a unique name; the shell
//!   page shows a notice with "Show in folder".
//! - `window.open`: same-origin popups (the Slides audience view) become real
//!   child windows that keep `window.opener`; web links open in the browser.
//! - Element fullscreen (`requestFullscreen`): wry enables WKPreferences
//!   `elementFullscreenEnabled` on macOS 12.3+ and Tauri maps WebView2's
//!   `ContainsFullScreenElementChanged` to window fullscreen on Windows, so
//!   nothing extra is needed here.

mod downloads;
mod links;
mod logging;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use studio_core::Paths;
use studio_server::{RunningServer, ServerConfig, DEFAULT_PORT};
use tauri::webview::{DownloadEvent, NewWindowResponse};
use tauri::{AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use url::Url;

use crate::downloads::Downloads;
use crate::links::Target;

/// Label of the main window.
const MAIN: &str = "main";
const TITLE: &str = "Image Studio";
/// Overrides the server port (tests, a second profile). Changing it shows an empty library.
const PORT_ENV: &str = "STUDIO_PORT";

/// What the app keeps for its whole run.
#[derive(Default)]
struct HostState {
    server: Mutex<Option<RunningServer>>,
    /// Keeps the log file writer alive.
    log_guard: Mutex<Option<tracing_appender::non_blocking::WorkerGuard>>,
}

/// Shared by every window's web view hooks.
struct Host {
    app: AppHandle,
    /// `http://127.0.0.1:<port>`
    origin: Url,
    downloads: Downloads,
    popups: AtomicU64,
}

/// Build and run the app. Returns when the app exits.
pub fn run() {
    let app = tauri::Builder::default()
        // Must be the first plugin: a second launch exits here and focuses us.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| focus_main(app)))
        .plugin(tauri_plugin_dialog::init())
        .manage(HostState::default())
        .setup(|app| {
            setup(app.handle())?;
            Ok(())
        })
        .build(tauri::generate_context!());

    let app = match app {
        Ok(app) => app,
        Err(error) => {
            tracing::error!("could not start: {error}");
            eprintln!("Image Studio could not start: {error}");
            std::process::exit(1);
        }
    };

    app.run(|app, event| match event {
        // Closing the main window ends the app, popups included.
        RunEvent::WindowEvent { label, event: WindowEvent::Destroyed, .. } if label == MAIN => app.exit(0),
        RunEvent::Exit => stop_server(app),
        _ => {}
    });
}

/// Resolve folders, start logging and the server, then open the window. A
/// server that cannot start is reported in a dialog (the app quits after it);
/// only failures to set up the app itself are returned as errors.
fn setup(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = app.path().app_data_dir()?;
    std::fs::create_dir_all(&data_dir)?;
    let paths = Paths::new(&data_dir);
    let guard = logging::init(&paths.logs_dir());
    let state = app.state::<HostState>();
    *lock(&state.log_guard) = guard;

    let version = app.package_info().version.to_string();
    tracing::info!("Image Studio {version} starting, data in {}", data_dir.display());

    let port = port_from_env();
    let config = ServerConfig { paths: paths.clone(), port, version, require_session: true };
    // `setup` runs on the main thread, outside the async runtime, so blocking
    // here only waits for the bind; the server itself runs on Tauri's runtime.
    let server = match tauri::async_runtime::block_on(studio_server::start(config)) {
        Ok(server) => server,
        Err(error) => {
            tracing::error!("server did not start on port {port}: {error:#}");
            fail_to_start(app, port, &error, &paths);
            return Ok(());
        }
    };
    tracing::info!("server listening on {}", server.origin);

    let origin = Url::parse(&server.origin)?;
    let launch = Url::parse(&server.launch_url)?;
    *lock(&state.server) = Some(server);

    let host = Arc::new(Host { app: app.clone(), origin, downloads: Downloads::default(), popups: AtomicU64::new(0) });
    let window = with_hooks(WebviewWindowBuilder::new(app, MAIN, WebviewUrl::External(launch)), &host)
        .title(TITLE)
        .inner_size(1440.0, 900.0)
        .min_inner_size(1024.0, 700.0)
        .center()
        .build()?;
    fit_to_screen(&window);
    Ok(())
}

/// The port from `STUDIO_PORT`, else [`DEFAULT_PORT`].
fn port_from_env() -> u16 {
    match std::env::var(PORT_ENV) {
        Ok(value) => match value.trim().parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => {
                tracing::warn!("{PORT_ENV}={value:?} is not a port number; using {DEFAULT_PORT}");
                DEFAULT_PORT
            }
        },
        Err(_) => DEFAULT_PORT,
    }
}

/// Attach the hooks every studio window needs (main window and popups).
fn with_hooks<'a>(
    builder: WebviewWindowBuilder<'a, tauri::Wry, AppHandle>,
    host: &Arc<Host>,
) -> WebviewWindowBuilder<'a, tauri::Wry, AppHandle> {
    let on_navigation = Arc::clone(host);
    let on_new_window = Arc::clone(host);
    let on_download = Arc::clone(host);
    builder
        .devtools(cfg!(debug_assertions))
        // Tauri's own file-drop handler would swallow HTML5 drag and drop
        // (dropping reference images into the studio) on Windows.
        .disable_drag_drop_handler()
        .on_navigation(move |url| on_navigation.allow_navigation(url))
        .on_new_window(move |url, features| on_new_window.new_window(url, features))
        .on_download(move |_webview, event| on_download.download(event))
}

impl Host {
    /// In-page navigation (top frame, and on macOS also subframes).
    fn allow_navigation(&self, url: &Url) -> bool {
        if let Some(id) = links::reveal_request(url, &self.origin) {
            self.reveal(id);
            return false;
        }
        match links::classify(url, &self.origin) {
            Target::App | Target::Data => true,
            Target::External => {
                open_external(url);
                false
            }
            Target::Blocked => {
                tracing::warn!("blocked navigation to {}", url.scheme());
                false
            }
        }
    }

    /// `window.open` / `target=_blank`.
    fn new_window(self: &Arc<Self>, url: Url, features: tauri::webview::NewWindowFeatures) -> NewWindowResponse<tauri::Wry> {
        match links::classify(&url, &self.origin) {
            Target::App => match self.popup(features) {
                Ok(window) => NewWindowResponse::Create { window },
                Err(error) => {
                    tracing::error!("could not open a popup window: {error}");
                    NewWindowResponse::Deny
                }
            },
            Target::External => {
                open_external(&url);
                NewWindowResponse::Deny
            }
            Target::Data | Target::Blocked => {
                tracing::warn!("blocked new window for a {} URL", url.scheme());
                NewWindowResponse::Deny
            }
        }
    }

    /// A child window for a same-origin `window.open`. It is handed back to the
    /// web view (`NewWindowResponse::Create`), which loads the requested page
    /// into it and keeps `window.opener`, so the Slides audience view can be
    /// written into by the studio. It starts on `about:blank` for that reason.
    fn popup(self: &Arc<Self>, features: tauri::webview::NewWindowFeatures) -> tauri::Result<WebviewWindow> {
        let label = format!("popup-{}", self.popups.fetch_add(1, Ordering::Relaxed) + 1);
        let blank = Url::parse("about:blank").map_err(tauri::Error::InvalidUrl)?;
        with_hooks(WebviewWindowBuilder::new(&self.app, label, WebviewUrl::External(blank)), self)
            .window_features(features)
            .title(TITLE)
            .on_document_title_changed(|window, title| {
                let title = if title.trim().is_empty() { TITLE.to_owned() } else { title };
                if let Err(error) = window.set_title(&title) {
                    tracing::debug!("popup title: {error}");
                }
            })
            .build()
    }

    fn download(&self, event: DownloadEvent<'_>) -> bool {
        match event {
            DownloadEvent::Requested { url, destination } => {
                let suggested = destination.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                let (id, path) = self.downloads.begin(url.as_str(), &suggested, &downloads::downloads_dir());
                tracing::info!("download {id} → {}", path.display());
                *destination = path;
                true
            }
            DownloadEvent::Finished { url, path, success } => {
                let Some(done) = self.downloads.finish(url.as_str(), path, success) else {
                    return true;
                };
                if success {
                    tracing::info!("download {} saved to {}", done.id, done.path.display());
                } else {
                    tracing::warn!("download {} failed ({})", done.id, done.path.display());
                }
                self.notify_download(done.id, &done.path, success);
                true
            }
            _ => true,
        }
    }

    /// Tell the shell page (main window) that a download finished.
    fn notify_download(&self, id: u64, path: &std::path::Path, ok: bool) {
        let Some(window) = self.app.get_webview_window(MAIN) else {
            return;
        };
        let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let info = serde_json::json!({ "id": id, "name": name, "ok": ok, "canReveal": ok });
        let script = format!("window.studioHost&&window.studioHost.downloadFinished({info})");
        if let Err(error) = window.eval(script) {
            tracing::debug!("download notice: {error}");
        }
    }

    /// Show a finished download in Finder / Explorer.
    fn reveal(&self, id: u64) {
        let Some(path) = self.downloads.path_of(id) else {
            tracing::warn!("reveal: unknown download {id}");
            return;
        };
        tauri::async_runtime::spawn_blocking(move || reveal_path(path));
    }
}

fn reveal_path(path: PathBuf) {
    if let Err(error) = tauri_plugin_opener::reveal_item_in_dir(&path) {
        tracing::warn!("could not reveal {}: {error}", path.display());
    }
}

/// Open a web link in the default browser (or a `mailto:` link in the mail app).
fn open_external(url: &Url) {
    let url = url.to_string();
    tauri::async_runtime::spawn_blocking(move || {
        if let Err(error) = tauri_plugin_opener::open_url(&url, None::<&str>) {
            tracing::warn!("could not open a link in the browser: {error}");
        }
    });
}

/// Bring the main window to the front (second launch).
fn focus_main(app: &AppHandle) {
    let Some(window) = app.get_webview_window(MAIN) else {
        return;
    };
    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();
}

/// Shrink the window to the screen's work area when 1440×900 does not fit
/// (small laptop screens), keeping the 1024×700 minimum.
fn fit_to_screen(window: &WebviewWindow) {
    let Ok(Some(monitor)) = window.current_monitor() else {
        return;
    };
    let area = monitor.work_area().size.to_logical::<f64>(monitor.scale_factor());
    if area.width >= 1440.0 && area.height >= 900.0 {
        return;
    }
    let width = (area.width * 0.94).clamp(1024.0, 1440.0);
    let height = (area.height * 0.94).clamp(700.0, 900.0);
    if window.set_size(tauri::LogicalSize::new(width, height)).is_ok() {
        let _ = window.center();
    }
}

/// Explain why the server did not start, then quit.
fn fail_to_start(app: &AppHandle, port: u16, error: &anyhow::Error, paths: &Paths) {
    let message = if port_unavailable(error) {
        format!(
            "Image Studio could not start because port {port} on this computer is already in use by another program.\n\n\
             Your image library is tied to this port, so Image Studio does not switch to another one. \
             Quit the program that uses port {port} and open Image Studio again."
        )
    } else {
        format!(
            "Image Studio could not start its local server.\n\n{error:#}\n\nDetails are in the log folder:\n{}",
            paths.logs_dir().display()
        )
    };
    let handle = app.clone();
    app.dialog()
        .message(message)
        .title("Image Studio could not start")
        .kind(MessageDialogKind::Error)
        .show(move |_| handle.exit(1));
}

/// True when the bind failed because the port is taken or reserved.
fn port_unavailable(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind;
    let io = error.chain().filter_map(|cause| cause.downcast_ref::<std::io::Error>()).any(|io| {
        matches!(io.kind(), ErrorKind::AddrInUse | ErrorKind::AddrNotAvailable)
            // Windows: WSAEACCES (10013) for ports in an excluded range.
            || io.raw_os_error() == Some(10013) && cfg!(windows)
    });
    let text = format!("{error:#}").to_ascii_lowercase();
    io || text.contains("address already in use") || text.contains("only one usage of each socket address")
}

/// Longest time quitting waits for the server to stop. Codex CLI runs live in
/// their own process group (Unix), so they do not die with the app: their
/// handlers must end (which sends `SIGTERM` to each tree) before the process
/// exits. A download still streaming through the proxy would hold the server
/// open, so the wait is capped.
const SHUTDOWN_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Stop the server on exit and wait until its request handlers have ended.
fn stop_server(app: &AppHandle) {
    let state = app.state::<HostState>();
    let server = lock(&state.server).take();
    if let Some(server) = server {
        server.shutdown.cancel();
        // RunEvent::Exit runs on the main thread, outside the runtime, so
        // blocking here only delays the exit while the workers clean up.
        let stopped = tauri::async_runtime::block_on(async {
            tokio::time::timeout(SHUTDOWN_LIMIT, server.stopped.cancelled()).await.is_ok()
        });
        if stopped {
            tracing::info!("server stopped");
        } else {
            tracing::warn!("server still busy after {} s; quitting anyway", SHUTDOWN_LIMIT.as_secs());
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_a_taken_port() {
        let in_use = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::AddrInUse)).context("bind 127.0.0.1:41807");
        assert!(port_unavailable(&in_use));
        let text = anyhow::anyhow!("failed to bind: Address already in use (os error 48)");
        assert!(port_unavailable(&text));
        let other = anyhow::anyhow!("studio-server is not implemented yet");
        assert!(!port_unavailable(&other));
    }

    #[test]
    fn a_real_bind_conflict_is_detected() {
        let first = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = first.local_addr().expect("addr").port();
        let second = std::net::TcpListener::bind(("127.0.0.1", port)).expect_err("port is taken");
        assert!(port_unavailable(&anyhow::Error::new(second)));
    }
}
