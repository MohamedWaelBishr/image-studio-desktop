//! Headless dev server:
//! `cargo run -p studio-server -- [--port N] [--data DIR] [--backups DIR] [--no-session]`.
//!
//! `--data` defaults to `$STUDIO_DATA_DIR`, else the desktop app's own data
//! folder. `--backups` sets the default backup folder (settings may still
//! override it). Prints the origin and the one-time launch URL.

use std::path::PathBuf;
use studio_core::Paths;
use studio_server::{ServerConfig, DEFAULT_PORT};
use tracing_subscriber::EnvFilter;

const USAGE: &str = "usage: studio-server [--port N] [--data DIR] [--backups DIR] [--no-session]";

struct Args {
    port: u16,
    data: Option<PathBuf>,
    backups: Option<PathBuf>,
    require_session: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args { port: DEFAULT_PORT, data: None, backups: None, require_session: true };
    let mut iter = std::env::args_os().skip(1);
    while let Some(arg) = iter.next() {
        let arg = arg.to_string_lossy().into_owned();
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag.to_string(), Some(value.to_string())),
            _ => (arg.clone(), None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            match inline.clone() {
                Some(value) => Ok(value),
                None => iter.next().map(|v| v.to_string_lossy().into_owned()).ok_or_else(|| format!("{name} needs a value")),
            }
        };
        match flag.as_str() {
            "--port" => args.port = value("--port")?.parse().map_err(|_| "--port must be a number from 0 to 65535".to_string())?,
            "--data" => args.data = Some(PathBuf::from(value("--data")?)),
            "--backups" => args.backups = Some(PathBuf::from(value("--backups")?)),
            "--no-session" => args.require_session = false,
            "-h" | "--help" => return Err(USAGE.to_string()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    Ok(args)
}

fn main() -> anyhow::Result<()> {
    // Must come first, before the runtime starts: when this executable is
    // started as the PDF worker it extracts the text and exits here.
    studio_media::pdf_worker_entry();
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(serve())
}

async fn serve() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    let args = match parse_args() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    let data_dir = args
        .data
        .or_else(|| std::env::var_os("STUDIO_DATA_DIR").filter(|v| !v.is_empty()).map(PathBuf::from))
        .unwrap_or_else(|| studio_core::paths::default_data_dir("com.imagestudio.desktop"));
    let mut paths = Paths::new(data_dir);
    if let Some(backups) = args.backups {
        paths.default_backup_dir = backups;
    }

    let server = studio_server::start(ServerConfig {
        paths: paths.clone(),
        port: args.port,
        version: env!("CARGO_PKG_VERSION").to_string(),
        require_session: args.require_session,
    })
    .await?;

    println!("Image Studio server on {}", server.origin);
    println!("data:    {}", paths.data_dir.display());
    println!("backups: {}", paths.default_backup_dir.display());
    if args.require_session {
        println!("open:    {}", server.launch_url);
    } else {
        println!("open:    {}/ (session check off)", server.origin);
    }

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = server.shutdown.cancelled() => {}
    }
    server.shutdown.cancel();
    Ok(())
}
