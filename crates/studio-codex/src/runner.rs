//! One `codex exec --json` run (port of `spawnCodex`, codex.js:209-296) and
//! the `codex login status` probe (codex.js:299-322).

use crate::js;
use crate::locate;
use crate::process::{command, ProcessTree};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use studio_core::{CancellationToken, StudioError, StudioResult};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// How much of stderr is kept (codex.js:270).
const STDERR_KEEP: usize = 8000;

/// How long `codex login status` may take (codex.js:309).
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// After the process is gone, how long its pipes may stay open (a grandchild holding them).
const DRAIN_GRACE: Duration = Duration::from_secs(5);

/// What a run reported.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub thread_id: Option<String>,
    /// Set when a turn failed, codex reported an error or the run timed out
    /// (`None` also stands for a falsy JS value).
    pub failure: Option<String>,
    pub last_message: Option<String>,
    /// Last three meaningful stderr lines joined with ` | `.
    pub stderr_tail: String,
}

/// The state built from `--json` events (codex.js:247-260).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Events {
    pub thread_id: Option<String>,
    pub failure: Option<String>,
    pub last_message: Option<String>,
}

impl Events {
    /// Read one stdout line (`handleLine`).
    pub(crate) fn handle_line(&mut self, line: &str) {
        if js::trim(line).is_empty() {
            return;
        }
        let Ok(Value::Object(event)) = serde_json::from_str::<Value>(line) else { return };
        let kind = event.get("type").and_then(Value::as_str);
        match kind {
            Some("thread.started") if event.get("thread_id").is_some_and(Value::is_string) => {
                self.thread_id = event.get("thread_id").and_then(Value::as_str).map(str::to_string);
            }
            Some("turn.failed") => {
                // `event.error?.message ?? 'turn failed'`
                let message = event.get("error").and_then(|error| error.as_object()).and_then(|error| error.get("message"));
                self.failure = match message {
                    None | Some(Value::Null) => Some("turn failed".into()),
                    Some(value) => js::truthy(value).then(|| js::to_string(value)),
                };
            }
            Some("error") if event.get("message").is_some_and(Value::is_string) => {
                self.failure = event.get("message").and_then(Value::as_str).filter(|message| !message.is_empty()).map(str::to_string);
            }
            Some("item.completed") => {
                let item = event.get("item").and_then(Value::as_object);
                if item.and_then(|item| item.get("type")).and_then(Value::as_str) == Some("agent_message") {
                    // `String(event.item.text ?? '').trim()`
                    let text = match item.and_then(|item| item.get("text")) {
                        None | Some(Value::Null) => String::new(),
                        Some(value) => js::to_string(value),
                    };
                    self.last_message = Some(js::trim(&text).to_string());
                }
                // item.completed with item.type === 'error' are config warnings; ignore.
            }
            _ => {}
        }
    }
}

/// `stderr = (stderr + chunk).slice(-8000)`: keep the last [`STDERR_KEEP`]
/// UTF-16 units (a character cut in half by the limit is dropped whole).
fn keep_tail(kept: &mut String, chunk: &str) {
    kept.push_str(chunk);
    let mut units: usize = kept.chars().map(char::len_utf16).sum();
    if units <= STDERR_KEEP {
        return;
    }
    let mut cut = 0;
    for c in kept.chars() {
        if units <= STDERR_KEEP {
            break;
        }
        units -= c.len_utf16();
        cut += c.len_utf8();
    }
    kept.drain(..cut);
}

/// The last three stderr lines worth showing (codex.js:286-290).
pub(crate) fn stderr_tail(stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !js::trim(line).is_empty())
        .filter(|line| !(line.contains("rmcp::") || line.contains("responses_websocket") || line.contains("malformed agent role")))
        .collect();
    lines[lines.len().saturating_sub(3)..].join(" | ")
}

/// Lock a mutex, recovering the data if a reader panicked while holding it.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A spawned task that is aborted when dropped (so readers never outlive a
/// dropped run) and whose output can be awaited in cancel-safe steps.
struct Task<T> {
    handle: JoinHandle<T>,
    finished: bool,
    output: Option<T>,
}

impl<T> Task<T> {
    fn spawn(future: impl std::future::Future<Output = T> + Send + 'static) -> Self
    where
        T: Send + 'static,
    {
        Self { handle: tokio::spawn(future), finished: false, output: None }
    }

    /// Wait for the task. Safe to drop half-way and call again.
    async fn finish(&mut self) {
        if !self.finished {
            let result = (&mut self.handle).await;
            self.output = result.ok();
            self.finished = true;
        }
    }

    fn take(&mut self) -> Option<T> {
        self.output.take()
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn spawn_error(bin: &Path, error: &std::io::Error) -> StudioError {
    if error.kind() == std::io::ErrorKind::NotFound {
        StudioError::new(format!("Codex CLI not found ({}). Install it, run \"codex login\", or set its path in the ⚙ panel.", bin.display()))
    } else {
        StudioError::new(format!("cannot start Codex CLI: {error}"))
    }
}

/// The error a cancelled run returns: the plugin's message, with the
/// "cancelled" status so the server knows nobody is waiting for it.
pub(crate) fn cancelled() -> StudioError {
    StudioError::status(StudioError::cancelled().status_or(499), "Codex CLI: request cancelled")
}

/// The command for `bin args…` with `CODEX_HOME` and a `PATH` that finds node.
async fn prepare(bin: &Path, args: &[OsString], codex_home: &Path) -> Result<tokio::process::Command, String> {
    let mut command = command(bin, args)?;
    command.env("CODEX_HOME", codex_home);
    if let Some(path) = locate::child_path(bin).await {
        command.env("PATH", path);
    }
    Ok(command)
}

/// Run `bin args…` with `stdin_text` on stdin and collect its `--json` events.
///
/// The prompt is written to `cwd/prompt.txt` and given to codex as its stdin
/// file: a file always ends, while a pipe's write end can leak into a process
/// spawned at the same moment (macOS has no atomic close-on-exec for pipes)
/// and leave codex waiting for the end of its prompt.
///
/// Returns `Err` when codex cannot start or `cancel` fires (the tree is
/// stopped first). A timeout is reported as `failure`, like the plugin.
pub(crate) async fn run(
    bin: &Path,
    args: Vec<OsString>,
    stdin_text: String,
    codex_home: &Path,
    cwd: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> StudioResult<Outcome> {
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    let prompt_file = cwd.join("prompt.txt");
    tokio::fs::write(&prompt_file, stdin_text.as_bytes()).await?;
    let stdin = tokio::fs::File::open(&prompt_file).await?.into_std().await;
    let mut command = prepare(bin, &args, codex_home).await.map_err(|reason| StudioError::new(format!("cannot start Codex CLI ({}): {reason}", bin.display())))?;
    command.current_dir(cwd).stdin(Stdio::from(stdin)).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut tree = ProcessTree::spawn(&mut command).map_err(|error| spawn_error(bin, &error))?;
    tracing::debug!("codex: started pid {:?}", tree.id());
    // Like the plugin's timer, the clock starts once the process runs.
    let deadline = Instant::now() + timeout;

    let child = tree.child_mut()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    // The readers publish as they go, so whatever arrived is kept even when a
    // pipe never closes.
    let events = Arc::new(Mutex::new(Events::default()));
    let stderr_text = Arc::new(Mutex::new(String::new()));
    let mut events_task = Task::spawn({
        let events = Arc::clone(&events);
        async move {
            let Some(stdout) = stdout else { return };
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let text = String::from_utf8_lossy(&line);
                        lock(&events).handle_line(text.strip_suffix('\n').unwrap_or(&text));
                    }
                }
            }
        }
    });
    let mut stderr_task = Task::spawn({
        let kept = Arc::clone(&stderr_text);
        async move {
            let Some(mut stderr) = stderr else { return };
            let mut buffer = vec![0u8; 8192];
            loop {
                match stderr.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => keep_tail(&mut lock(&kept), &String::from_utf8_lossy(&buffer[..read])),
                }
            }
        }
    });

    let mut timed_out = false;
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            tree.shutdown().await;
            return Err(cancelled());
        }
        _ = tokio::time::sleep_until(deadline) => timed_out = true,
        // Exit status is not used: like the plugin, only the events decide.
        _ = tree.wait() => {}
    }
    if !timed_out {
        // The process is gone; read what is left in its pipes. A grandchild
        // that still holds them open gets a short grace, then is stopped.
        let drain_until = deadline.min(Instant::now() + DRAIN_GRACE);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                tree.shutdown().await;
                return Err(cancelled());
            }
            _ = tokio::time::sleep_until(drain_until) => timed_out = drain_until == deadline,
            _ = async { tokio::join!(events_task.finish(), stderr_task.finish()) } => {}
        }
    }
    // Stops the group when it timed out; after a normal exit it only kills leftovers.
    tree.shutdown().await;
    let _ = tokio::time::timeout(DRAIN_GRACE, async { tokio::join!(events_task.finish(), stderr_task.finish()) }).await;
    drop((events_task, stderr_task));
    let events = std::mem::take(&mut *lock(&events));
    let stderr = std::mem::take(&mut *lock(&stderr_text));
    let mut outcome = Outcome {
        thread_id: events.thread_id,
        failure: events.failure,
        last_message: events.last_message,
        stderr_tail: stderr_tail(&stderr),
    };
    if timed_out {
        outcome.failure = Some(format!("timed out after {} s", js::round(timeout.as_millis() as f64 / 1000.0)));
    }
    Ok(outcome)
}

/// `{ bin, ok, detail }` from `codex login status` (codex.js:299-322).
pub(crate) async fn probe(bin: &Path, codex_home: &Path) -> Value {
    let bin_text = bin.to_string_lossy().to_string();
    let result = |ok: bool, detail: String| json!({ "bin": bin_text, "ok": ok, "detail": detail });
    let args = [OsString::from("login"), OsString::from("status")];
    let mut command = match prepare(bin, &args, codex_home).await {
        Ok(command) => command,
        Err(reason) => return result(false, reason),
    };
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut tree = match ProcessTree::spawn(&mut command) {
        Ok(tree) => tree,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return result(false, format!("Codex CLI not found ({})", bin.display())),
        Err(error) => return result(false, error.to_string()),
    };
    let (stdout, stderr) = match tree.child_mut() {
        Ok(child) => (child.stdout.take(), child.stderr.take()),
        Err(error) => return result(false, error.to_string()),
    };
    // stdout and stderr go into one buffer in arrival order, like the plugin.
    let collect = async move {
        let mut out = Vec::new();
        let (mut stdout, mut stderr) = (stdout, stderr);
        let mut a = [0u8; 4096];
        let mut b = [0u8; 4096];
        while stdout.is_some() || stderr.is_some() {
            tokio::select! {
                read = async { match stdout.as_mut() { Some(pipe) => pipe.read(&mut a).await, None => std::future::pending().await } } => match read {
                    Ok(0) | Err(_) => stdout = None,
                    Ok(n) => out.extend_from_slice(&a[..n]),
                },
                read = async { match stderr.as_mut() { Some(pipe) => pipe.read(&mut b).await, None => std::future::pending().await } } => match read {
                    Ok(0) | Err(_) => stderr = None,
                    Ok(n) => out.extend_from_slice(&b[..n]),
                },
            }
        }
        out
    };
    let mut collect = Task::spawn(collect);
    let status = match tokio::time::timeout(PROBE_TIMEOUT, tree.wait()).await {
        Ok(status) => status.ok(),
        Err(_) => {
            tree.shutdown().await;
            None
        }
    };
    let _ = tokio::time::timeout(DRAIN_GRACE, collect.finish()).await;
    let out = collect.take().unwrap_or_default();
    let out = String::from_utf8_lossy(&out);
    let code = status.and_then(|status| status.code());
    // `out.trim().split('\n').slice(-1)[0] || \`exit ${code}\``
    let last = js::trim(&out).rsplit('\n').next().unwrap_or("").to_string();
    let detail = if last.is_empty() { format!("exit {}", code.map_or_else(|| "null".to_string(), |code| code.to_string())) } else { last };
    result(code == Some(0), detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_follow_the_plugin() {
        let mut events = Events::default();
        for line in [
            "",
            "not json",
            "42",
            "null",
            r#"{"type":"thread.started","thread_id":7}"#,
            r#"{"type":"thread.started","thread_id":"abc-123"}"#,
            r#"{"type":"item.completed","item":{"type":"error","message":"harmless config warning"}}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"  DONE \n"}}"#,
        ] {
            events.handle_line(line);
        }
        assert_eq!(events.thread_id.as_deref(), Some("abc-123"));
        assert_eq!(events.last_message.as_deref(), Some("DONE"));
        assert_eq!(events.failure, None);

        events.handle_line(r#"{"type":"turn.failed","error":{"message":"usage limit reached"}}"#);
        assert_eq!(events.failure.as_deref(), Some("usage limit reached"));
        events.handle_line(r#"{"type":"turn.failed"}"#);
        assert_eq!(events.failure.as_deref(), Some("turn failed"));
        events.handle_line(r#"{"type":"error","message":5}"#);
        assert_eq!(events.failure.as_deref(), Some("turn failed"));
        events.handle_line(r#"{"type":"error","message":"stream disconnected"}"#);
        assert_eq!(events.failure.as_deref(), Some("stream disconnected"));
        events.handle_line(r#"{"type":"item.completed","item":{"type":"agent_message","text":12}}"#);
        assert_eq!(events.last_message.as_deref(), Some("12"));
        events.handle_line(r#"{"type":"item.completed","item":{"type":"agent_message"}}"#);
        assert_eq!(events.last_message.as_deref(), Some(""));
    }

    #[test]
    fn stderr_keeps_8000_utf16_units_like_slice() {
        let mut kept = String::new();
        keep_tail(&mut kept, &"a".repeat(7990));
        keep_tail(&mut kept, &"é".repeat(20));
        // JS counts "é" as one unit, not two bytes.
        assert_eq!(kept.chars().count(), 8000);
        assert!(kept.ends_with(&"é".repeat(20)));
        assert!(kept.starts_with("aaaa"));
        let mut kept = String::new();
        keep_tail(&mut kept, &"汉".repeat(9000));
        assert_eq!(kept.chars().count(), 8000);
        // An emoji is two units: the one the cut splits is dropped whole.
        let mut kept = String::from("x");
        keep_tail(&mut kept, &"😀".repeat(4000));
        assert_eq!(kept, "😀".repeat(4000));
        let mut kept = String::from("😀");
        keep_tail(&mut kept, &format!("x{}", "😀".repeat(3999)));
        assert_eq!(kept.chars().map(char::len_utf16).sum::<usize>(), 7999);
    }

    #[test]
    fn stderr_tail_keeps_three_useful_lines() {
        let stderr = "one\n\n  \nrmcp::transport noise\ntwo\r\nresponses_websocket: x\nthree\nfour\nmalformed agent role\n";
        assert_eq!(stderr_tail(stderr), "two | three | four");
        assert_eq!(stderr_tail(""), "");
    }
}
