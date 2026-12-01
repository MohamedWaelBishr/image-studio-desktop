//! Finding the codex binary and building the environment it runs in.
//!
//! A GUI app does not inherit the user's login-shell `PATH` on macOS (it gets
//! `/usr/bin:/bin:/usr/sbin:/sbin` from launchd), so an npm-installed `codex`
//! (a Node script) would find neither itself nor `node`. [`child_path`] adds
//! the usual install folders and the `PATH` the login shell prints.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::Duration;
use std::sync::OnceLock;

/// How long the login shell may take to print its `PATH`.
#[cfg(unix)]
const LOGIN_SHELL_TIMEOUT: Duration = Duration::from_secs(3);

/// `PATH` entries printed by the user's login shell, read once per launch.
static LOGIN_PATH: OnceLock<Vec<PathBuf>> = OnceLock::new();

/// The home folder like Node's `os.homedir()` (codex.js:18, 44): `USERPROFILE`
/// on Windows (where `HOME` may be set by Git Bash or MSYS to something else),
/// `HOME` elsewhere.
fn home() -> Option<PathBuf> {
    let order = if cfg!(windows) { ["USERPROFILE", "HOME"] } else { ["HOME", "USERPROFILE"] };
    order.into_iter().find_map(env_dir)
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from)
}

/// Folders to put in front of the inherited `PATH` (codex.js:17-28 without the binary names).
pub(crate) fn extra_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if cfg!(unix) {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
        if let Some(home) = home() {
            for sub in [".local/bin", ".npm-global/bin", ".bun/bin", "Library/pnpm"] {
                dirs.push(home.join(sub));
            }
        }
    }
    dirs
}

/// Well-known install locations, most preferred first.
fn candidates() -> Vec<PathBuf> {
    let mut list = Vec::new();
    if let Some(bin) = env_dir("CODEX_BIN") {
        list.push(bin);
    }
    #[cfg(unix)]
    {
        // codex.js:21-26, same order.
        if let Some(home) = home() {
            list.push(home.join(".local/bin/codex"));
        }
        list.push(PathBuf::from("/opt/homebrew/bin/codex"));
        list.push(PathBuf::from("/usr/local/bin/codex"));
        if let Some(home) = home() {
            list.push(home.join(".npm-global/bin/codex"));
            list.push(home.join(".bun/bin/codex"));
            list.push(home.join("Library/pnpm/codex"));
        }
    }
    #[cfg(windows)]
    {
        // Native binaries first: they need neither cmd.exe nor node.
        if let Some(local) = env_dir("LOCALAPPDATA") {
            list.push(local.join(r"Programs\codex\codex.exe"));
            list.push(local.join(r"Microsoft\WinGet\Links\codex.exe"));
        }
        if let Some(profile) = env_dir("USERPROFILE") {
            list.push(profile.join(r".cargo\bin\codex.exe"));
            list.push(profile.join(r".local\bin\codex.exe"));
        }
        if let Some(scoop) = env_dir("SCOOP") {
            list.push(scoop.join(r"shims\codex.exe"));
        }
        if let Some(profile) = env_dir("USERPROFILE") {
            list.push(profile.join(r"scoop\shims\codex.exe"));
        }
        if let Some(program_files) = env_dir("ProgramFiles") {
            list.push(program_files.join(r"WinGet\Links\codex.exe"));
        }
        if let Some(appdata) = env_dir("APPDATA") {
            list.push(appdata.join(r"npm\codex.cmd"));
        }
    }
    list
}

/// True when `path` is a file this process may run.
fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(metadata) = std::fs::metadata(path) else { return false };
        if !metadata.is_file() {
            return false;
        }
        let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
        // SAFETY: `c_path` is a valid NUL-terminated string for the duration of the call.
        unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
    }
    #[cfg(windows)]
    {
        let runnable = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| WINDOWS_RUNNABLE.iter().any(|known| ext.eq_ignore_ascii_case(known)));
        runnable && std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
    }
    #[cfg(not(any(unix, windows)))]
    {
        path.is_file()
    }
}

/// File extensions Windows can start directly or through `cmd.exe`.
const WINDOWS_RUNNABLE: [&str; 4] = ["exe", "cmd", "bat", "com"];

/// The files to try for a path the user gave. On Windows a path without a
/// runnable extension (for example npm's `…\npm\codex`, which `where codex`
/// lists first but is a shell script) also tries `codex.exe` and `codex.cmd`
/// next to it.
fn spellings(path: PathBuf, windows: bool) -> Vec<PathBuf> {
    let runnable = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| WINDOWS_RUNNABLE.iter().any(|known| ext.eq_ignore_ascii_case(known)));
    if !windows || runnable {
        return vec![path];
    }
    let with = |ext: &str| {
        let mut name = path.clone().into_os_string();
        name.push(ext);
        PathBuf::from(name)
    };
    vec![with(".exe"), with(".cmd"), path]
}

/// Names to look for in each `PATH` folder, most preferred first.
fn path_names() -> &'static [&'static str] {
    if cfg!(windows) {
        &["codex.exe", "codex.cmd"]
    } else {
        &["codex"]
    }
}

/// First match of `names` across `dirs` (all folders for the first name, then the next name).
fn search_dirs(dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    names.iter().find_map(|name| dirs.iter().map(|dir| dir.join(name)).find(|file| is_executable(file)))
}

fn inherited_path() -> Vec<PathBuf> {
    std::env::var_os("PATH").map(|path| std::env::split_paths(&path).collect()).unwrap_or_default()
}

/// Resolve the binary (see [`crate::resolve_bin`]).
pub(crate) async fn resolve(configured: Option<&str>) -> PathBuf {
    let configured = configured.map(crate::js::trim).filter(|value| !value.is_empty()).map(PathBuf::from);
    let first = {
        let configured = configured.clone();
        tokio::task::spawn_blocking(move || {
            configured
                .into_iter()
                .chain(candidates())
                .flat_map(|file| spellings(file, cfg!(windows)))
                .find(|file| is_executable(file))
        })
            .await
            .ok()
            .flatten()
    };
    if let Some(found) = first {
        return found;
    }
    // Then every PATH folder: the login shell's (nvm, asdf, volta…) and our own.
    let mut dirs = login_path().await;
    dirs.extend(inherited_path());
    let found = tokio::task::spawn_blocking(move || search_dirs(&dirs, path_names())).await.ok().flatten();
    found.unwrap_or_else(|| PathBuf::from("codex"))
}

/// `configured`, else `$CODEX_HOME`, else `~/.codex` (codex.js:42-45).
pub(crate) fn codex_home(configured: Option<&str>) -> PathBuf {
    if let Some(value) = configured.map(crate::js::trim).filter(|value| !value.is_empty()) {
        return PathBuf::from(value);
    }
    if let Some(home) = env_dir("CODEX_HOME") {
        return home;
    }
    home().unwrap_or_else(|| PathBuf::from(".")).join(".codex")
}

/// The `PATH` the login shell prints (empty on Windows, on failure or after 3 s).
///
/// The shell runs once per launch on a blocking thread with plain `std`
/// process handling, so the cached answer never depends on which async
/// runtime asked first.
pub(crate) async fn login_path() -> Vec<PathBuf> {
    if let Some(dirs) = LOGIN_PATH.get() {
        return dirs.clone();
    }
    tokio::task::spawn_blocking(|| LOGIN_PATH.get_or_init(read_login_path).clone()).await.unwrap_or_default()
}

/// Printed around `$PATH` so text from profile scripts (a greeting, a
/// `.zlogout` message, output without a final newline) is never mistaken for it.
const PATH_MARK: &str = "__IMAGE_STUDIO_PATH__";

#[cfg(unix)]
fn read_login_path() -> Vec<PathBuf> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let shell = env_dir("SHELL").unwrap_or_else(|| PathBuf::from(if cfg!(target_os = "macos") { "/bin/zsh" } else { "/bin/sh" }));
    let script = login_script();
    let child = {
        let _guard = crate::process::spawn_lock();
        Command::new(&shell)
            .args(["-l", "-c", script.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
    };
    let Ok(mut child) = child else { return Vec::new() };
    let Some(mut stdout) = child.stdout.take() else { return Vec::new() };
    let (sender, receiver) = std::sync::mpsc::channel();
    // The pipe is read on its own thread so a hung profile cannot block past
    // the timeout. It answers as soon as the marked PATH is complete, so a
    // daemon started by the profile that keeps stdout open does not matter.
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            match stdout.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    bytes.extend_from_slice(&buffer[..read]);
                    if marked_path(&String::from_utf8_lossy(&bytes)).is_some() {
                        break;
                    }
                }
            }
        }
        let _ = sender.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    let result = receiver.recv_timeout(LOGIN_SHELL_TIMEOUT);
    if result.is_err() {
        tracing::debug!("login shell {} did not print PATH within 3 s", shell.display());
    }
    // Done with it either way (it may still be running `.zlogout` or be hung):
    // end its group, then reap it.
    if let Ok(pgid) = i32::try_from(child.id()) {
        // SAFETY: plain syscall on the group this function created (the child is not reaped yet).
        unsafe { libc::killpg(pgid, libc::SIGKILL) };
    }
    let _ = child.wait();
    result.map(|text| parse_login_path(&text)).unwrap_or_default()
}

#[cfg(not(unix))]
fn read_login_path() -> Vec<PathBuf> {
    Vec::new()
}

/// What the login shell runs: `$PATH` between two markers on its own line.
#[cfg_attr(not(unix), allow(dead_code))]
fn login_script() -> String {
    format!("printf '\\n{PATH_MARK}%s{PATH_MARK}\\n' \"$PATH\"")
}

/// The text between the first pair of [`PATH_MARK`]s.
fn marked_path(output: &str) -> Option<&str> {
    let start = output.find(PATH_MARK)? + PATH_MARK.len();
    let len = output[start..].find(PATH_MARK)?;
    Some(&output[start..start + len])
}

/// Absolute entries of the marked `PATH` the shell printed.
#[cfg_attr(not(unix), allow(dead_code))]
fn parse_login_path(output: &str) -> Vec<PathBuf> {
    let Some(path) = marked_path(output) else { return Vec::new() };
    std::env::split_paths(path.trim()).filter(|dir| dir.is_absolute()).collect()
}

/// `PATH` for a codex child: the binary's own folder (npm puts `node` next to
/// `codex` under nvm), the usual install folders, the login shell's `PATH`,
/// then the inherited one, without duplicates.
pub(crate) async fn child_path(bin: &Path) -> Option<OsString> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(parent) = bin.parent().filter(|parent| parent.is_absolute()) {
        dirs.push(parent.to_path_buf());
    }
    dirs.extend(extra_dirs());
    dirs.extend(login_path().await);
    dirs.extend(inherited_path());
    let mut seen = std::collections::HashSet::new();
    // A folder whose name holds the separator (`:` or `"`) cannot be listed;
    // skip it instead of losing the whole PATH.
    dirs.retain(|dir| !dir.as_os_str().is_empty() && std::env::join_paths([dir]).is_ok() && seen.insert(dir.clone()));
    std::env::join_paths(dirs).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_path_is_read_between_markers() {
        let expected: Vec<PathBuf> = if cfg!(windows) { Vec::new() } else { vec!["/opt/homebrew/bin".into(), "/usr/bin".into(), "/bin".into()] };
        // A greeting without a final newline, and a goodbye from .zlogout after the PATH.
        let output = format!("Welcome!\n{PATH_MARK}/opt/homebrew/bin:/usr/bin:relative:/bin{PATH_MARK}\nBye from .zlogout\n");
        assert_eq!(parse_login_path(&output), expected);
        let glued = format!("no newline here{PATH_MARK}/opt/homebrew/bin:/usr/bin:/bin{PATH_MARK}");
        assert_eq!(parse_login_path(&glued), expected);
        assert!(parse_login_path("Welcome!\n/usr/bin:/bin").is_empty());
        assert!(parse_login_path(&format!("{PATH_MARK}/usr/bin")).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn login_shell_output_is_parsed_from_a_real_shell() {
        use std::os::unix::fs::PermissionsExt;
        // A "shell" whose profile prints before and after the command.
        let dir = tempfile::tempdir().unwrap();
        let shell = dir.path().join("shell");
        std::fs::write(&shell, "#!/bin/sh\nprintf 'hello from profile'\nshift; shift\nPATH=/x/bin:/y/bin\neval \"$1\"\necho 'goodbye'\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = std::process::Command::new(&shell)
            .args(["-l", "-c", &login_script()])
            .output()
            .unwrap();
        let dirs = parse_login_path(&String::from_utf8_lossy(&output.stdout));
        assert_eq!(dirs, vec![PathBuf::from("/x/bin"), PathBuf::from("/y/bin")]);
    }

    #[test]
    fn windows_paths_without_an_extension_try_exe_and_cmd() {
        let npm = PathBuf::from(r"C:\Users\A\AppData\Roaming\npm\codex");
        assert_eq!(
            spellings(npm.clone(), true),
            vec![PathBuf::from(r"C:\Users\A\AppData\Roaming\npm\codex.exe"), PathBuf::from(r"C:\Users\A\AppData\Roaming\npm\codex.cmd"), npm.clone()]
        );
        let cmd = PathBuf::from(r"C:\npm\codex.CMD");
        assert_eq!(spellings(cmd.clone(), true), vec![cmd]);
        // Elsewhere a path is taken as given.
        assert_eq!(spellings(npm.clone(), false), vec![npm]);
    }

    #[test]
    fn codex_home_prefers_configured() {
        assert_eq!(codex_home(Some("  /tmp/x  ")), PathBuf::from("/tmp/x"));
        // JavaScript's trim(): U+FEFF and U+3000 go, U+0085 stays.
        assert_eq!(codex_home(Some("\u{feff}/tmp/x\u{3000}")), PathBuf::from("/tmp/x"));
        assert_eq!(codex_home(Some("/tmp/x\u{85}")), PathBuf::from("/tmp/x\u{85}"));
        assert!(codex_home(None).is_absolute() || std::env::var_os("HOME").is_none());
    }

    #[tokio::test]
    async fn configured_binary_wins_when_executable() {
        let dir = tempfile::tempdir().unwrap();
        let name = if cfg!(windows) { "codex.cmd" } else { "codex" };
        let file = dir.path().join(name);
        std::fs::write(&file, "echo").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let configured = file.to_string_lossy().to_string();
        assert_eq!(resolve(Some(&format!(" {configured} "))).await, file);
        // A missing configured path falls through to discovery.
        let missing = dir.path().join("nope").to_string_lossy().to_string();
        assert_ne!(resolve(Some(&missing)).await, dir.path().join("nope"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_executable_configured_binary_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("codex");
        std::fs::write(&file, "echo").unwrap();
        assert_ne!(resolve(Some(&file.to_string_lossy())).await, file);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_path_starts_with_bin_dir_and_extras() {
        let path = child_path(Path::new("/some/node/bin/codex")).await.unwrap();
        let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
        assert_eq!(dirs[0], PathBuf::from("/some/node/bin"));
        assert_eq!(dirs[1], PathBuf::from("/opt/homebrew/bin"));
        assert!(dirs.contains(&PathBuf::from("/usr/local/bin")));
        let unique: std::collections::HashSet<_> = dirs.iter().collect();
        assert_eq!(unique.len(), dirs.len());
        // A binary in a folder named with the separator still gets the usual folders.
        let path = child_path(Path::new("/odd:dir/codex")).await.unwrap();
        let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
        assert_eq!(dirs[0], PathBuf::from("/opt/homebrew/bin"));
    }
}
