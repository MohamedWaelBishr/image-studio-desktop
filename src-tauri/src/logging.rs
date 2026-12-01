//! Logging: a daily log file in `<data dir>/logs` (two weeks kept), plus stderr
//! in debug builds. `STUDIO_LOG` (or `RUST_LOG`) sets the filter, default `info`.

use std::path::Path;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};

/// Log files kept (one per day).
const KEEP_DAYS: usize = 14;

/// Install the global subscriber. Keep the returned guard alive for the whole
/// run: dropping it flushes and stops the file writer.
pub fn init(logs_dir: &Path) -> Option<WorkerGuard> {
    let filter = EnvFilter::try_from_env("STUDIO_LOG")
        .or_else(|_| EnvFilter::try_from_default_env())
        .unwrap_or_else(|_| EnvFilter::new("info"));

    let file = std::fs::create_dir_all(logs_dir)
        .map_err(|error| error.to_string())
        .and_then(|()| {
            RollingFileAppender::builder()
                .rotation(Rotation::DAILY)
                .filename_prefix("image-studio")
                .filename_suffix("log")
                .max_log_files(KEEP_DAYS)
                .build(logs_dir)
                .map_err(|error| error.to_string())
        });
    let (file_layer, guard, file_error) = match file {
        Ok(appender) => {
            let (writer, guard) = tracing_appender::non_blocking(appender);
            (Some(fmt::layer().with_ansi(false).with_writer(writer)), Some(guard), None)
        }
        Err(error) => (None, None, Some(error)),
    };
    let stderr_layer = cfg!(debug_assertions).then(|| fmt::layer().with_writer(std::io::stderr));

    let installed = tracing_subscriber::registry().with(filter).with(file_layer).with(stderr_layer).try_init();
    if let Err(error) = installed {
        eprintln!("image-studio: logging was already set up: {error}");
    }
    if let Some(error) = file_error {
        tracing::warn!("no log file in {}: {error}", logs_dir.display());
    }
    install_panic_hook();
    guard
}

/// Write panics to the log as well as stderr, so crashes in a release build
/// (no console on Windows) leave a trace.
fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        previous(info);
    }));
}
