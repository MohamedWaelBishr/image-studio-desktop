//! `run_image`, `run_json` and `probe` against a fake codex (a shell script
//! that mirrors the fake in the plugin's test-server.mjs:91-135).
#![cfg(unix)]

use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use studio_codex::{probe, run_image, run_image_with_timeout, run_json, run_json_job, CodexOptions, ImageJob, JsonJob};
use studio_core::CancellationToken;

/// What the fake writes for a generated image.
const FAKE_PNG: &[u8] = b"\x89PNG\r\n\x1a\nFAKEIMAGE";

/// The fake codex. Logs argv (one per line), stdin, CODEX_HOME and PATH into
/// `$FAKE_LOG_DIR`, then acts on words in the prompt.
const FAKE: &str = r#"#!/bin/sh
log="${FAKE_LOG_DIR:?}"
if [ "$1" = "login" ]; then
  if [ -f "$log/probe-fail" ]; then exit 3; fi
  echo "Some banner"
  sleep 0.3
  echo "Logged in using ChatGPT" >&2
  exit 0
fi
: > "$log/args"
for arg in "$@"; do printf '%s\n' "$arg" >> "$log/args"; done
stdin=$(cat)
printf '%s' "$stdin" > "$log/stdin"
printf '%s' "$CODEX_HOME" > "$log/home"
printf '%s' "$PATH" > "$log/path"
pwd > "$log/cwd"
out=""; schema=""; prev=""; : > "$log/images"
for arg in "$@"; do
  [ "$prev" = "-o" ] && out="$arg"
  [ "$prev" = "--output-schema" ] && schema="$arg"
  [ "$prev" = "-i" ] && wc -c < "$arg" | tr -d ' ' >> "$log/images"
  prev="$arg"
done
hang() {
  echo $$ > "$log/pid.tmp" && mv "$log/pid.tmp" "$log/pid"
  sleep 60 &
  echo $! > "$log/sleep.tmp" && mv "$log/sleep.tmp" "$log/sleep"
  wait
  exit 0
}
case "$stdin" in *STUBBORN*) trap '' TERM; hang;; *HANG*) hang;; esac
# LINGER: leave a grandchild that keeps stdout open, then exit on our own.
linger() {
  sleep 60 &
  echo $! > "$log/sleep.tmp" && mv "$log/sleep.tmp" "$log/sleep"
  echo $$ > "$log/pid.tmp" && mv "$log/pid.tmp" "$log/pid"
}
if [ -n "$schema" ]; then
  cp "$schema" "$log/schema"
  echo '{"type":"thread.started","thread_id":"vision"}'
  case "$stdin" in
    *FENCED*) printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"```json\n{\"fenced\":true}\n```"}}';;
    *GARBAGE*) echo 'warn: rmcp::client noise' >&2; echo 'model refused to answer' >&2; echo 'not json' > "$out";;
    *) echo '{"slides":[{"image":1,"issues":[]}]}' > "$out";;
  esac
  exit 0
fi
tid="thread-$$"
echo "{\"type\":\"thread.started\",\"thread_id\":\"$tid\"}"
echo '{"type":"item.completed","item":{"type":"error","message":"harmless config warning"}}'
case "$stdin" in
  *PLEASE_FAIL*) echo '{"type":"turn.failed","error":{"message":"usage limit reached"}}'; exit 1;;
  *NO_IMAGE*) echo '{"type":"item.completed","item":{"type":"agent_message","text":"I cannot draw that."}}'; exit 0;;
  *STDERR_ONLY*) echo 'first' >&2; echo 'second' >&2; echo 'third' >&2; echo 'fourth' >&2; exit 2;;
esac
dir="$CODEX_HOME/generated_images/$tid"
mkdir -p "$dir"
case "$stdin" in *LINGER*) linger;; esac
printf 'old' > "$dir/a-old.webp"
touch -t 200001010000 "$dir/a-old.webp"
printf '\211PNG\r\n\032\nFAKEIMAGE' > "$dir/exec-1.png"
printf 'ignored' > "$dir/notes.txt"
echo '{"type":"item.completed","item":{"type":"agent_message","text":"DONE"}}'
"#;

struct Fake {
    _dir: tempfile::TempDir,
    root: PathBuf,
    options: CodexOptions,
}

impl Fake {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let bin = root.join("bin").join("codex");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, FAKE).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir_all(root.join("log")).unwrap();
        let options = CodexOptions { bin, codex_home: root.join("codex-home") };
        Self { _dir: dir, root, options }
    }

    fn log(&self, name: &str) -> String {
        std::fs::read_to_string(self.root.join("log").join(name)).unwrap_or_default()
    }

    fn log_path(&self, name: &str) -> PathBuf {
        self.root.join("log").join(name)
    }
}

/// The fake reads its log folder from the environment; every test uses its
/// own folder, so the variable is set per child through a wrapper script.
fn with_log_dir(fake: &Fake) -> CodexOptions {
    use std::os::unix::fs::PermissionsExt;
    let wrapper = fake.root.join("bin").join("codex-wrapper");
    let script = format!("#!/bin/sh\nFAKE_LOG_DIR='{}' exec '{}' \"$@\"\n", fake.root.join("log").display(), fake.options.bin.display());
    std::fs::write(&wrapper, script).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    CodexOptions { bin: wrapper, codex_home: fake.options.codex_home.clone() }
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks whether the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

async fn wait_for_file(path: &Path) -> i32 {
    let start = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse() {
                return pid;
            }
        }
        assert!(start.elapsed() < Duration::from_secs(20), "fake codex never wrote {}", path.display());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn assert_gone(pids: &[i32], within: Duration) {
    let start = Instant::now();
    while pids.iter().any(|pid| alive(*pid)) {
        assert!(start.elapsed() < within, "processes {pids:?} still alive after {within:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn image_run_passes_args_stdin_and_reads_newest_png() {
    let fake = Fake::new();
    let options = with_log_dir(&fake);
    let job = ImageJob {
        prompt: "a red fox".into(),
        images: vec![vec![1; 10], vec![2; 20]],
        mask: Some(vec![3; 30]),
        markup: Some(vec![4; 40]),
        model: Some(" gpt-5 ".into()),
    };
    let png = run_image(&options, job, CancellationToken::new()).await.unwrap();
    assert_eq!(png, FAKE_PNG);

    let args: Vec<String> = fake.log("args").lines().map(str::to_string).collect();
    let work = PathBuf::from(&args[9]);
    let file = |name: &str| work.join(name).to_string_lossy().to_string();
    let expected = vec![
        "exec".to_string(),
        "--json".into(),
        "--skip-git-repo-check".into(),
        "--ephemeral".into(),
        "--ignore-user-config".into(),
        "--ignore-rules".into(),
        "-s".into(),
        "read-only".into(),
        "-C".into(),
        work.to_string_lossy().to_string(),
        "-c".into(),
        "model_reasoning_effort=\"low\"".into(),
        "-m".into(),
        "gpt-5".into(),
        "-i".into(),
        file("input-1.png"),
        "-i".into(),
        file("input-2.png"),
        "-i".into(),
        file("markup.png"),
        "-i".into(),
        file("mask.png"),
        "-".into(),
    ];
    assert_eq!(args, expected);
    assert!(work.file_name().unwrap().to_string_lossy().starts_with("gipg-codex-"));
    assert_eq!(fake.log("images").lines().collect::<Vec<_>>(), ["10", "20", "40", "30"]);
    assert!(fake.log("stdin").starts_with("Use your image generation tool to create exactly ONE image"));
    assert!(fake.log("stdin").ends_with("\n\nRequest:\na red fox"));
    assert_eq!(fake.log("home"), options.codex_home.to_string_lossy());
    assert_eq!(fake.log("cwd").trim_end(), std::fs::canonicalize(&work).unwrap_or(work.clone()).to_string_lossy());
    // The child finds node next to codex and in the usual install folders.
    let path = fake.log("path");
    assert!(path.starts_with(&fake.root.join("bin").to_string_lossy().to_string()), "{path}");
    assert!(path.contains("/opt/homebrew/bin") && path.contains("/usr/local/bin"), "{path}");

    // The temp folder is removed afterwards (off the async thread, so allow a moment).
    let start = Instant::now();
    while work.exists() {
        assert!(start.elapsed() < Duration::from_secs(5), "work folder left behind");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn image_run_reports_failures_like_the_plugin() {
    let fake = Fake::new();
    let options = with_log_dir(&fake);
    let run = |prompt: &str| run_image(&options, ImageJob { prompt: prompt.into(), ..Default::default() }, CancellationToken::new());
    assert_eq!(run("PLEASE_FAIL").await.unwrap_err().message, "Codex CLI: usage limit reached");
    assert_eq!(run("NO_IMAGE").await.unwrap_err().message, "Codex CLI: I cannot draw that.");
    assert_eq!(run("STDERR_ONLY").await.unwrap_err().message, "Codex CLI: second | third | fourth");
    // Image model names never become `-m`.
    let _ = run_image(&options, ImageJob { prompt: "x".into(), model: Some("gpt-image-2".into()), ..Default::default() }, CancellationToken::new()).await;
    assert!(!fake.log("args").lines().any(|line| line == "-m"));
}

#[tokio::test]
async fn missing_binary_is_reported() {
    let options = CodexOptions { bin: PathBuf::from("/definitely/not/here/codex"), codex_home: std::env::temp_dir() };
    let error = run_image(&options, ImageJob::default(), CancellationToken::new()).await.unwrap_err();
    assert_eq!(error.message, "Codex CLI not found (/definitely/not/here/codex). Install it, run \"codex login\", or set its path in the ⚙ panel.");
    let error = run_json(&options, "p".into(), vec![], json!({}), CancellationToken::new()).await.unwrap_err();
    assert!(error.message.starts_with("Codex CLI not found"));
}

#[tokio::test]
async fn json_run_writes_schema_and_reads_answer() {
    let fake = Fake::new();
    let options = with_log_dir(&fake);
    let schema = json!({ "type": "object", "required": ["slides"], "properties": { "slides": { "type": "array" } } });
    let answer = run_json(&options, "proofread this".into(), vec![vec![9; 12], vec![8; 13]], schema.clone(), CancellationToken::new()).await.unwrap();
    assert_eq!(answer, json!({ "slides": [{ "image": 1, "issues": [] }] }));
    assert_eq!(fake.log("schema"), serde_json::to_string(&schema).unwrap());
    assert_eq!(fake.log("images").lines().collect::<Vec<_>>(), ["12", "13"]);
    assert_eq!(
        fake.log("stdin"),
        "Do not run shell commands, do not read or write files, do not generate images and do not ask questions. Only look at the attached images and answer.\n\nproofread this"
    );
    let args: Vec<String> = fake.log("args").lines().map(str::to_string).collect();
    let work = PathBuf::from(&args[9]);
    let tail: Vec<String> = args[args.len() - 5..].to_vec();
    assert_eq!(
        tail,
        [
            "--output-schema".to_string(),
            work.join("schema.json").to_string_lossy().to_string(),
            "-o".into(),
            work.join("answer.json").to_string_lossy().to_string(),
            "-".into()
        ]
    );
    assert_eq!(args[12..16], ["-i".to_string(), work.join("image-1.png").to_string_lossy().to_string(), "-i".into(), work.join("image-2.png").to_string_lossy().to_string()]);
}

#[tokio::test]
async fn json_run_falls_back_to_last_message_and_reports_bad_json() {
    let fake = Fake::new();
    let options = with_log_dir(&fake);
    let fenced = run_json_job(&options, JsonJob { prompt: "FENCED".into(), model: Some("o4-mini".into()), ..Default::default() }, Duration::from_secs(60), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(fenced, json!({ "fenced": true }));
    assert!(fake.log("args").lines().any(|line| line == "o4-mini"));
    let error = run_json(&options, "GARBAGE".into(), vec![], json!({}), CancellationToken::new()).await.unwrap_err();
    assert_eq!(error.message, "Codex CLI: model refused to answer");
}

async fn started(fake: &Fake) -> (i32, i32) {
    let pid = wait_for_file(&fake.log_path("pid")).await;
    let sleeper = wait_for_file(&fake.log_path("sleep")).await;
    assert!(alive(pid) && alive(sleeper));
    (pid, sleeper)
}

#[tokio::test]
async fn cancel_kills_the_whole_tree() {
    let fake = Fake::new();
    let options = with_log_dir(&fake);
    let cancel = CancellationToken::new();
    let run = tokio::spawn({
        let cancel = cancel.clone();
        async move { run_image(&options, ImageJob { prompt: "HANG".into(), ..Default::default() }, cancel).await }
    });
    let (pid, sleeper) = started(&fake).await;
    cancel.cancel();
    let error = run.await.unwrap().unwrap_err();
    assert!(error.is_cancelled(), "{error:?}");
    assert_eq!(error.message, "Codex CLI: request cancelled");
    assert_gone(&[pid, sleeper], Duration::from_secs(10)).await;
}

#[tokio::test]
async fn dropping_the_future_kills_the_whole_tree() {
    let fake = Fake::new();
    let options = with_log_dir(&fake);
    let run = tokio::spawn(async move { run_json(&options, "HANG".into(), vec![], json!({}), CancellationToken::new()).await });
    let (pid, sleeper) = started(&fake).await;
    run.abort();
    let _ = run.await;
    assert_gone(&[pid, sleeper], Duration::from_secs(10)).await;
}

#[tokio::test]
async fn sigterm_is_followed_by_sigkill() {
    let fake = Fake::new();
    let options = with_log_dir(&fake);
    let cancel = CancellationToken::new();
    let run = tokio::spawn({
        let cancel = cancel.clone();
        async move { run_image(&options, ImageJob { prompt: "STUBBORN".into(), ..Default::default() }, cancel).await }
    });
    let (pid, sleeper) = started(&fake).await;
    let start = Instant::now();
    cancel.cancel();
    assert!(run.await.unwrap().unwrap_err().is_cancelled());
    assert_gone(&[pid, sleeper], Duration::from_secs(10)).await;
    assert!(start.elapsed() >= Duration::from_secs(2), "SIGTERM was ignored, so only the SIGKILL after the grace period can end it");
}

#[tokio::test]
async fn timeout_kills_and_reports() {
    let fake = Fake::new();
    let options = with_log_dir(&fake);
    // macOS scans a freshly written script on its first runs, which can take
    // seconds under load; start it once so the short time limit measures codex.
    assert_eq!(probe(&options).await["ok"], true);
    let run = tokio::spawn(async move { run_image_with_timeout(&options, ImageJob { prompt: "HANG".into(), ..Default::default() }, Duration::from_millis(1500), CancellationToken::new()).await });
    let (pid, sleeper) = started(&fake).await;
    let error = run.await.unwrap().unwrap_err();
    assert_eq!(error.message, "Codex CLI: timed out after 2 s");
    assert!(!error.is_cancelled());
    assert_gone(&[pid, sleeper], Duration::from_secs(10)).await;
}

#[tokio::test]
async fn leftover_grandchild_is_killed_after_a_normal_exit() {
    let fake = Fake::new();
    let options = with_log_dir(&fake);
    let start = Instant::now();
    // codex exits on its own, but a grandchild keeps its stdout open: the run
    // reads for a short grace period, then stops what is left of the group.
    let png = run_image(&options, ImageJob { prompt: "LINGER".into(), ..Default::default() }, CancellationToken::new()).await.unwrap();
    assert_eq!(png, FAKE_PNG);
    assert!(start.elapsed() < Duration::from_secs(20));
    let sleeper = wait_for_file(&fake.log_path("sleep")).await;
    assert_gone(&[sleeper], Duration::from_secs(5)).await;
}

#[tokio::test]
async fn dropping_the_future_after_codex_exited_kills_leftovers() {
    let fake = Fake::new();
    let options = with_log_dir(&fake);
    let run = tokio::spawn(async move { run_image(&options, ImageJob { prompt: "LINGER".into(), ..Default::default() }, CancellationToken::new()).await });
    let pid = wait_for_file(&fake.log_path("pid")).await;
    let sleeper = wait_for_file(&fake.log_path("sleep")).await;
    // Wait until codex itself has exited, so the run is in its drain phase.
    assert_gone(&[pid], Duration::from_secs(10)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(alive(sleeper));
    run.abort();
    let _ = run.await;
    assert_gone(&[sleeper], Duration::from_secs(5)).await;
}

#[tokio::test]
async fn already_cancelled_never_starts() {
    let fake = Fake::new();
    let options = with_log_dir(&fake);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = run_image(&options, ImageJob { prompt: "x".into(), ..Default::default() }, cancel).await.unwrap_err();
    assert!(error.is_cancelled());
    assert!(fake.log("args").is_empty());
}

#[tokio::test]
async fn probe_reports_login_status() {
    let fake = Fake::new();
    let options = with_log_dir(&fake);
    let result = probe(&options).await;
    assert_eq!(result, json!({ "bin": options.bin.to_string_lossy(), "ok": true, "detail": "Logged in using ChatGPT" }));
    let keys: Vec<&String> = result.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["bin", "ok", "detail"]);

    std::fs::write(fake.log_path("probe-fail"), "").unwrap();
    assert_eq!(probe(&options).await, json!({ "bin": options.bin.to_string_lossy(), "ok": false, "detail": "exit 3" }));

    let missing = CodexOptions { bin: PathBuf::from("/nope/codex"), codex_home: options.codex_home.clone() };
    assert_eq!(probe(&missing).await, json!({ "bin": "/nope/codex", "ok": false, "detail": "Codex CLI not found (/nope/codex)" }));
}

#[tokio::test]
async fn resolve_bin_uses_configured_fake() {
    let fake = Fake::new();
    let configured = fake.options.bin.to_string_lossy().to_string();
    assert_eq!(studio_codex::resolve_bin(Some(&configured)).await, fake.options.bin);
    // A configured path that does not exist falls back to discovery.
    let found: PathBuf = studio_codex::resolve_bin(Some("/nope/codex")).await;
    assert_ne!(found, PathBuf::from("/nope/codex"));
}
