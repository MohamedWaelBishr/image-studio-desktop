//! Local Real-ESRGAN (ncnn-vulkan) upscaler (port of `lib/upscaler.js`).
//!
//! Images are upscaled on this computer's GPU (Vulkan, or Metal through
//! MoltenVK on macOS); no image leaves it. The binary comes from the official
//! Real-ESRGAN v0.2.5.0 release, pinned by size and SHA-256, and is installed
//! into `<data>/upscaler` on request. `Settings::upscaler_bin` points at
//! another copy instead.

use crate::cleanup::{kill_and_wait, CleanupGuard};
use crate::jsstr::js_trim;
use futures::StreamExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;
use studio_core::util::random_hex;
use studio_core::{CancellationToken, Paths, Settings, StudioError, StudioResult};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

/// Largest upload accepted by `/upscale` (`MAX_UPSCALE_INPUT_BYTES`, upscaler.js:26).
pub const MAX_UPSCALE_INPUT_BYTES: usize = 60 * 1024 * 1024;
/// Largest input side accepted; the 4× result is at most 8192 px (upscaler.js:25).
pub const MAX_UPSCALE_INPUT_SIDE: u32 = 2048;
/// Models the studio may ask for: photo/general and illustration. Both are 4×.
pub const UPSCALE_MODELS: [&str; 2] = ["realesrgan-x4plus", "realesrgan-x4plus-anime"];
/// Scale every model runs at.
pub const UPSCALE_SCALE: u32 = 4;
/// Time limit for one upscale (the plugin's `run` default, upscaler.js:69).
pub const UPSCALE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Time limit for a whole install (the route's `AbortSignal.timeout`, index.js:1149).
pub const INSTALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Unpacked size allowed for a release archive (the real ones are under 100 MB).
const MAX_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;
/// Demo files shipped in the release archives, not needed to upscale.
const DEMO_FILES: [&str; 3] = ["input.jpg", "input2.jpg", "onepiece_demo.mp4"];

/// A usable upscaler binary and the models next to it.
#[derive(Debug, Clone)]
pub struct Upscaler {
    pub bin: std::path::PathBuf,
    pub models_dir: std::path::PathBuf,
    pub models: Vec<String>,
    /// `config` (from settings) or `installed` (managed install).
    pub source: String,
}

/// The pinned release for this OS/arch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub url: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

/// Official release archives, pinned (`UPSCALER_RELEASES`, upscaler.js:15),
/// keyed by Node's `process.platform` names.
pub const UPSCALER_RELEASES: [(&str, Release); 3] = [
    (
        "darwin",
        Release {
            url: "https://github.com/xinntao/Real-ESRGAN/releases/download/v0.2.5.0/realesrgan-ncnn-vulkan-20220424-macos.zip",
            bytes: 51_817_124,
            sha256: "e0ad05580abfeb25f8d8fb55aaf7bedf552c375b5b4d9bd3c8d59764d2cc333a",
        },
    ),
    (
        "win32",
        Release {
            url: "https://github.com/xinntao/Real-ESRGAN/releases/download/v0.2.5.0/realesrgan-ncnn-vulkan-20220424-windows.zip",
            bytes: 45_474_481,
            sha256: "abc02804e17982a3be33675e4d471e91ea374e65b70167abc09e31acb412802d",
        },
    ),
    (
        "linux",
        Release {
            url: "https://github.com/xinntao/Real-ESRGAN/releases/download/v0.2.5.0/realesrgan-ncnn-vulkan-20220424-ubuntu.zip",
            bytes: 46_931_474,
            sha256: "e5aa6eb131234b87c0c51f82b89390f5e3e642b7b70f2b9bbe95b6a285a40c96",
        },
    ),
];

/// This OS as Node's `process.platform` names it (`darwin`, `win32`, `linux`, ...).
pub fn platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

/// `UPSCALER_RELEASES[platform]`.
pub fn release_for(platform: &str) -> Option<Release> {
    UPSCALER_RELEASES.iter().find(|(name, _)| *name == platform).map(|(_, release)| release.clone())
}

/// `UPSCALER_RELEASES[process.platform]` for the running OS (None on unsupported ones).
///
/// The Linux build is x64 only, so other Linux architectures get `None` (the
/// plugin's `installable` was false there too). The macOS build is universal.
pub fn release() -> Option<Release> {
    if platform() == "linux" && std::env::consts::ARCH != "x86_64" {
        return None;
    }
    release_for(platform())
}

/// File name of the upscaler binary on this OS.
pub fn bin_name() -> &'static str {
    if cfg!(windows) {
        "realesrgan-ncnn-vulkan.exe"
    } else {
        "realesrgan-ncnn-vulkan"
    }
}

/// `modelsIn(dir)`: the known models with both `.param` and `.bin` in `dir`.
async fn models_in(dir: &Path) -> Vec<String> {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else { return Vec::new() };
    let mut names = HashSet::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        if let Some(name) = entry.file_name().to_str() {
            names.insert(name.to_owned());
        }
    }
    UPSCALE_MODELS
        .iter()
        .filter(|model| names.contains(&format!("{model}.param")) && names.contains(&format!("{model}.bin")))
        .map(|model| (*model).to_owned())
        .collect()
}

/// `resolveUpscaler` (upscaler.js:52): settings `upscalerBin` first, then
/// `<data>/upscaler`. The first candidate that exists and has at least one
/// model wins. `upscalerModels` (absolute) overrides `<bin dir>/models`.
///
/// Unlike the plugin, `PATH` is not searched: a desktop app's `PATH` is not
/// the user's shell `PATH`, and an explicit setting is clearer.
pub async fn resolve(paths: &Paths, settings: &Settings) -> Option<Upscaler> {
    let mut candidates = Vec::new();
    if let Some(bin) = Settings::absolute(&settings.upscaler_bin) {
        candidates.push((bin, "config"));
    }
    candidates.push((paths.upscaler_dir().join(bin_name()), "installed"));
    for (bin, source) in candidates {
        if tokio::fs::metadata(&bin).await.is_err() {
            continue;
        }
        let models_dir = Settings::absolute(&settings.upscaler_models)
            .unwrap_or_else(|| bin.parent().map(Path::to_path_buf).unwrap_or_default().join("models"));
        let models = models_in(&models_dir).await;
        if !models.is_empty() {
            return Some(Upscaler { bin, models_dir, models, source: source.to_owned() });
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Install
// ---------------------------------------------------------------------------

/// Download, verify (size + SHA-256) and unpack the pinned release into
/// `paths.upscaler_dir()`. Returns `{ bin, ... }` like `installUpscaler`.
///
/// Errors: 400 when there is no build for this OS/arch; otherwise no status
/// (the route answers 502) with the plugin's messages. Limited to
/// [`INSTALL_TIMEOUT`]; cancelling or dropping it removes the partial download.
pub async fn install(http: &reqwest::Client, paths: &Paths, cancel: CancellationToken) -> StudioResult<serde_json::Value> {
    let platform = platform();
    if platform == "linux" && std::env::consts::ARCH != "x86_64" {
        return Err(StudioError::status(400, "the Real-ESRGAN Linux build is x64 only"));
    }
    let release = release().ok_or_else(|| StudioError::status(400, format!("no Real-ESRGAN build for {platform}")))?;
    install_release(http, paths, &release, cancel).await
}

/// [`install`] with an explicit release (tests serve their own archive).
pub async fn install_release(
    http: &reqwest::Client,
    paths: &Paths,
    release: &Release,
    cancel: CancellationToken,
) -> StudioResult<Value> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(StudioError::cancelled()),
        result = tokio::time::timeout(INSTALL_TIMEOUT, install_inner(http, paths, release)) => {
            result.unwrap_or_else(|_| Err(StudioError::new("The operation was aborted due to timeout")))
        }
    }
}

/// `<path><suffix>` (e.g. `upscaler.tmp-1a2b3c4d`), a sibling of `path`.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

async fn install_inner(http: &reqwest::Client, paths: &Paths, release: &Release) -> StudioResult<Value> {
    let target = paths.upscaler_dir();
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let work = with_suffix(&target, &format!(".tmp-{}", random_hex(4)));
    tokio::fs::create_dir_all(&work).await?;
    let work_guard = CleanupGuard::new(&work);
    let result = async {
        let zip = work.join("release.zip");
        download(http, release, &zip).await?;
        let unpacked = work.join("files");
        let root = tokio::task::spawn_blocking(move || unpack(&zip, &unpacked))
            .await
            .map_err(|error| StudioError::new(error.to_string()))??;
        for name in DEMO_FILES {
            let _ = tokio::fs::remove_file(root.join(name)).await;
        }
        let bin = root.join(bin_name());
        make_executable(&bin).await?;
        if models_in(&root.join("models")).await.is_empty() {
            return Err(StudioError::new("the release archive has no models"));
        }
        swap_into_place(&root, &target).await?;
        Ok(json!({ "bin": target.join(bin_name()).to_string_lossy() }))
    }
    .await;
    work_guard.cleanup().await;
    result
}

/// Download `release.url` to `file`, checking size and SHA-256 on the way
/// (`download`, upscaler.js:161).
async fn download(http: &reqwest::Client, release: &Release, file: &Path) -> StudioResult<()> {
    let response = http.get(release.url).send().await.map_err(|error| {
        tracing::warn!("upscaler download failed: {error}");
        StudioError::new("fetch failed")
    })?;
    if !response.status().is_success() {
        return Err(StudioError::new(format!("download failed ({})", response.status().as_u16())));
    }
    let mut out = tokio::fs::File::create(file).await?;
    let mut hash = Sha256::new();
    let mut bytes: u64 = 0;
    let mut stream = response.bytes_stream();
    let written = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| StudioError::new(error.to_string()))?;
            bytes += chunk.len() as u64;
            if bytes > release.bytes {
                return Err(StudioError::new("download is larger than expected"));
            }
            hash.update(&chunk);
            out.write_all(&chunk).await?;
        }
        Ok(())
    }
    .await;
    // Wait for tokio's background write and close the file even on failure,
    // so the caller can delete it (Windows refuses to delete open files).
    let flushed = out.flush().await;
    drop(out);
    written?;
    flushed?;
    let digest: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if bytes != release.bytes || !digest.eq_ignore_ascii_case(release.sha256) {
        return Err(StudioError::new(
            "the download does not match the pinned Real-ESRGAN release (size or SHA-256 differ); nothing was installed",
        ));
    }
    Ok(())
}

/// Unpack `zip` into `dest` (blocking) and return the folder that holds the
/// upscaler binary. Entries that would land outside `dest` (absolute paths,
/// `..`) fail the install; symbolic links are skipped.
fn unpack(zip: &Path, dest: &Path) -> StudioResult<PathBuf> {
    std::fs::create_dir_all(dest)?;
    let file = std::fs::File::open(zip)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|error| StudioError::new(format!("the release archive cannot be opened: {error}")))?;
    let mut total: u64 = 0;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| StudioError::new(format!("the release archive cannot be read: {error}")))?;
        let name = entry.name().to_owned();
        let relative = entry
            .enclosed_name()
            .filter(|path| path.components().all(|part| matches!(part, std::path::Component::Normal(_) | std::path::Component::CurDir)))
            .ok_or_else(|| StudioError::new(format!("the release archive has an unsafe path: {name}")))?;
        if entry.is_symlink() {
            tracing::warn!("upscaler install: skipping symbolic link {name}");
            continue;
        }
        let out = dest.join(relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut writer = std::fs::File::create(&out)?;
        let allowed = MAX_UNPACKED_BYTES - total;
        let copied = std::io::copy(&mut (&mut entry).take(allowed + 1), &mut writer)
            .map_err(|error| StudioError::new(format!("the release archive cannot be read: {error}")))?;
        writer.flush()?;
        total += copied;
        if total > MAX_UNPACKED_BYTES {
            return Err(StudioError::new("the release archive is too large when unpacked"));
        }
    }
    find_binary(dest, 4).ok_or_else(|| StudioError::new("the release archive has no upscaler binary"))
}

/// The shallowest folder under `dir` (at most `depth` levels down) holding the
/// upscaler binary.
fn find_binary(dir: &Path, depth: usize) -> Option<PathBuf> {
    let mut level = vec![dir.to_path_buf()];
    for _ in 0..=depth {
        let mut next = Vec::new();
        for folder in level {
            if folder.join(bin_name()).is_file() {
                return Some(folder);
            }
            let Ok(entries) = std::fs::read_dir(&folder) else { continue };
            let mut children: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
                .map(|entry| entry.path())
                .collect();
            children.sort();
            next.extend(children);
        }
        level = next;
    }
    None
}

/// `chmod 755` on Unix; nothing to do on Windows.
async fn make_executable(bin: &Path) -> StudioResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755)).await?;
    }
    #[cfg(not(unix))]
    {
        let _ = bin;
    }
    Ok(())
}

/// Replace `target` with `prepared`: the old install is moved aside first and
/// put back if the new one cannot be moved in, so a failed install never
/// leaves the app without the upscaler it had.
async fn swap_into_place(prepared: &Path, target: &Path) -> StudioResult<()> {
    let old = with_suffix(target, &format!(".old-{}", random_hex(4)));
    let had_old = match tokio::fs::rename(target, &old).await {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    if let Err(error) = tokio::fs::rename(prepared, target).await {
        if had_old {
            let _ = tokio::fs::rename(&old, target).await;
        }
        return Err(error.into());
    }
    if had_old {
        CleanupGuard::new(old).cleanup().await;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Run
// ---------------------------------------------------------------------------

/// `imageExtension(buffer)` (upscaler.js:99): `png`, `jpg` or `webp`.
pub fn image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[..4] == [0x89, 0x50, 0x4e, 0x47] {
        Some("png")
    } else if bytes.len() >= 3 && bytes[..3] == [0xff, 0xd8, 0xff] {
        Some("jpg")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

fn u16_be(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from(u16::from_be_bytes([*bytes.get(at)?, *bytes.get(at + 1)?])))
}

fn u16_le(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from(u16::from_le_bytes([*bytes.get(at)?, *bytes.get(at + 1)?])))
}

fn u24_le(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes([*bytes.get(at)?, *bytes.get(at + 1)?, *bytes.get(at + 2)?, 0]))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<[u8; 4]> {
    bytes.get(at..at + 4)?.try_into().ok()
}

/// `imageSize(buffer)` → `(width, height)` for png/jpeg/webp (upscaler.js:107).
pub fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    match image_extension(bytes)? {
        "png" if bytes.len() >= 24 => {
            Some((u32::from_be_bytes(u32_at(bytes, 16)?), u32::from_be_bytes(u32_at(bytes, 20)?)))
        }
        "jpg" => {
            let mut i = 2;
            while i + 9 < bytes.len() {
                if bytes[i] != 0xff {
                    return None;
                }
                let marker = bytes[i + 1];
                let length = u16_be(bytes, i + 2)? as usize;
                if (0xc0..=0xcf).contains(&marker) && ![0xc4, 0xc8, 0xcc].contains(&marker) {
                    return Some((u16_be(bytes, i + 7)?, u16_be(bytes, i + 5)?));
                }
                i += 2 + length;
            }
            None
        }
        "webp" if bytes.len() >= 30 => match &bytes[12..16] {
            b"VP8 " => Some((u16_le(bytes, 26)? & 0x3fff, u16_le(bytes, 28)? & 0x3fff)),
            b"VP8L" => {
                let bits = u32::from_le_bytes(u32_at(bytes, 21)?);
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            b"VP8X" => Some((1 + u24_le(bytes, 24)?, 1 + u24_le(bytes, 27)?)),
            _ => None,
        },
        _ => None,
    }
}

/// `runUpscale` (upscaler.js:137): upscale one image 4× and return the PNG bytes.
///
/// Errors: 400 for an unknown model or a non-image, 413 for an input above
/// [`MAX_UPSCALE_INPUT_BYTES`] or [`MAX_UPSCALE_INPUT_SIDE`], 499 when
/// cancelled; otherwise no status (the route answers 502). The process is
/// killed on cancel, on timeout and when this future is dropped.
pub async fn run(upscaler: &Upscaler, input: Vec<u8>, model: &str, cancel: CancellationToken) -> StudioResult<Vec<u8>> {
    if !UPSCALE_MODELS.contains(&model) || !upscaler.models.iter().any(|m| m == model) {
        return Err(StudioError::status(400, format!("unknown upscale model: {model}")));
    }
    if input.len() > MAX_UPSCALE_INPUT_BYTES {
        return Err(StudioError::status(413, "request body too large"));
    }
    let ext = image_extension(&input).ok_or_else(|| StudioError::status(400, "send a PNG, JPEG or WebP image"))?;
    if let Some((width, height)) = image_size(&input) {
        if width.max(height) > MAX_UPSCALE_INPUT_SIDE {
            return Err(StudioError::status(
                413,
                format!(
                    "the image is {width}\u{d7}{height}; the local upscaler takes images up to {MAX_UPSCALE_INPUT_SIDE} px on the long side"
                ),
            ));
        }
    }
    let dir = std::env::temp_dir().join(format!("gipg-upscale-{}", random_hex(6)));
    tokio::fs::create_dir_all(&dir).await?;
    let guard = CleanupGuard::new(&dir);
    let result = async {
        let in_file = guard.path().join(format!("in.{ext}"));
        let out_file = guard.path().join("out.png");
        tokio::fs::write(&in_file, &input).await?;
        let args: Vec<OsString> = vec![
            "-i".into(),
            in_file.into_os_string(),
            "-o".into(),
            out_file.clone().into_os_string(),
            "-n".into(),
            model.into(),
            "-s".into(),
            UPSCALE_SCALE.to_string().into(),
            "-m".into(),
            upscaler.models_dir.clone().into_os_string(),
            "-f".into(),
            "png".into(),
        ];
        run_process(&upscaler.bin, &args, upscaler.bin.parent(), &cancel, UPSCALE_TIMEOUT).await?;
        match tokio::fs::read(&out_file).await {
            Ok(out) if image_extension(&out) == Some("png") => Ok(out),
            _ => Err(StudioError::new(
                "the upscaler did not write an image (is a GPU with Vulkan or Metal support available?)",
            )),
        }
    }
    .await;
    guard.cleanup().await;
    result
}

/// Append `chunk` to `tail`, keeping its last 4000 characters.
fn keep_tail(tail: &Mutex<String>, chunk: &[u8]) {
    let Ok(mut tail) = tail.lock() else { return };
    tail.push_str(&String::from_utf8_lossy(chunk));
    let count = tail.chars().count();
    if count > 4000 {
        let cut = tail.char_indices().nth(count - 4000).map(|(index, _)| index).unwrap_or(0);
        tail.drain(..cut);
    }
}

async fn pump(reader: Option<impl AsyncRead + Unpin>, tail: &Mutex<String>) {
    let Some(mut reader) = reader else { return };
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => keep_tail(tail, &buffer[..read]),
        }
    }
}

/// `run(cmd, args)` (upscaler.js:69): run a program, keep the last 4000
/// characters of its output, fail on a non-zero exit, kill it on cancel,
/// timeout or drop. On Windows no console window is shown.
async fn run_process(
    bin: &Path,
    args: &[OsString],
    cwd: Option<&Path>,
    cancel: &CancellationToken,
    timeout: Duration,
) -> StudioResult<String> {
    let mut command = tokio::process::Command::new(bin);
    command.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    if let Some(cwd) = cwd.filter(|dir| !dir.as_os_str().is_empty()) {
        command.current_dir(cwd);
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let spawned = {
        let _guard = studio_core::process::spawn_lock();
        command.spawn()
    };
    let mut child = spawned.map_err(|error| StudioError::new(format!("spawn {} {error}", bin.display())))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let tail = Mutex::new(String::new());
    enum Outcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        Cancelled,
        TimedOut,
    }
    let outcome = {
        let work = async {
            tokio::join!(pump(stdout, &tail), pump(stderr, &tail));
            child.wait().await
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Outcome::Cancelled,
            result = tokio::time::timeout(timeout, work) => match result {
                Ok(status) => Outcome::Exited(status),
                Err(_) => Outcome::TimedOut,
            },
        }
    };
    let output = tail.into_inner().unwrap_or_default();
    match outcome {
        Outcome::Cancelled => {
            kill_and_wait(&mut child).await;
            Err(StudioError::cancelled())
        }
        Outcome::TimedOut => {
            kill_and_wait(&mut child).await;
            let minutes = (timeout.as_secs_f64() / 60.0).round();
            Err(StudioError::new(format!("{} took longer than {minutes} min", bin.display())))
        }
        Outcome::Exited(Err(error)) => Err(error.into()),
        Outcome::Exited(Ok(status)) if status.success() => Ok(output),
        Outcome::Exited(Ok(status)) => {
            let name = bin.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let code = status.code().map(|c| c.to_string()).unwrap_or_else(|| "null".to_owned());
            let lines: Vec<&str> = js_trim(&output).split('\n').collect();
            let last = lines[lines.len().saturating_sub(3)..].join(" ");
            Err(StudioError::new(format!("{name} exited with code {code}: {last}")))
        }
    }
}

#[cfg(test)]
mod tests;
