//! Runs the Codex CLI (`codex exec`) to make images and answer JSON vision
//! checks on the user's ChatGPT plan (port of `lib/codex.js`).
//!
//! - [`resolve_bin`] / [`codex_home`]: which binary and `CODEX_HOME` to use.
//! - [`probe`]: `codex login status` for the settings panel.
//! - [`run_image`]: one image via codex's built-in image tool; the PNG is read
//!   from `$CODEX_HOME/generated_images/<thread_id>/`.
//! - [`run_json`]: codex looks at images and answers JSON forced into a schema.
//! - [`vision`]: prompts and parsers for the slide / ad / worksheet checks.
//!
//! Every run stops the whole codex process tree when it is cancelled, times
//! out, or its future is dropped.

mod js;
mod locate;
mod process;
mod runner;
pub mod vision;

use serde_json::Value;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;
use studio_core::{CancellationToken, StudioError, StudioResult};

/// How long one image may take (codex.js:109).
pub const IMAGE_TIMEOUT: Duration = Duration::from_secs(600);

/// How long one JSON vision check may take (codex.js:160).
pub const JSON_TIMEOUT: Duration = Duration::from_secs(300);

/// Which codex binary and `CODEX_HOME` to use.
#[derive(Debug, Clone)]
pub struct CodexOptions {
    pub bin: PathBuf,
    pub codex_home: PathBuf,
}

/// Absolute path to the codex binary: `configured` when it is usable, else the
/// first usable candidate (macOS and Windows install locations), else bare `codex`.
///
/// Order: `configured`, `$CODEX_BIN`, the plugin's list (codex.js:17-28:
/// `~/.local/bin`, `/opt/homebrew/bin`, `/usr/local/bin`, `~/.npm-global/bin`,
/// `~/.bun/bin`, `~/Library/pnpm`) or on Windows `%LOCALAPPDATA%\Programs\codex`,
/// WinGet links, `%USERPROFILE%\.cargo\bin`, Scoop shims, then `%APPDATA%\npm\codex.cmd`;
/// then a search of the login shell's and this process's `PATH`
/// (`codex.exe` before `codex.cmd` on Windows).
pub async fn resolve_bin(configured: Option<&str>) -> PathBuf {
    locate::resolve(configured).await
}

/// `configured`, else `$CODEX_HOME`, else `~/.codex`.
pub fn codex_home(configured: Option<&str>) -> PathBuf {
    locate::codex_home(configured)
}

/// Same JSON object as the plugin's `probeCodex(bin, codexHome)`:
/// `{ bin, ok, detail }` where `detail` is the last line `codex login status`
/// printed (or `exit <code>`).
pub async fn probe(options: &CodexOptions) -> Value {
    runner::probe(&options.bin, &options.codex_home).await
}

/// One image request (`images` are reference images; `mask`/`markup` optional).
#[derive(Debug, Clone, Default)]
pub struct ImageJob {
    pub prompt: String,
    pub images: Vec<Vec<u8>>,
    pub mask: Option<Vec<u8>>,
    pub markup: Option<Vec<u8>>,
    pub model: Option<String>,
}

/// One JSON vision request (the plugin's `runCodexJson` options).
#[derive(Debug, Clone, Default)]
pub struct JsonJob {
    pub prompt: String,
    pub images: Vec<Vec<u8>>,
    /// JSON Schema the answer is forced into (`--output-schema`).
    pub schema: Value,
    pub model: Option<String>,
}

/// Make one image; returns PNG bytes. Cancelling (or dropping the future)
/// kills the whole codex process tree.
pub async fn run_image(options: &CodexOptions, job: ImageJob, cancel: CancellationToken) -> StudioResult<Vec<u8>> {
    run_image_with_timeout(options, job, IMAGE_TIMEOUT, cancel).await
}

/// Ask codex to look at `images` and answer JSON matching `schema`.
pub async fn run_json(options: &CodexOptions, prompt: String, images: Vec<Vec<u8>>, schema: Value, cancel: CancellationToken) -> StudioResult<Value> {
    run_json_job(options, JsonJob { prompt, images, schema, model: None }, JSON_TIMEOUT, cancel).await
}

/// The instruction sent on stdin for an image (codex.js:79-93).
fn build_instruction(prompt: &str, input_count: usize, has_mask: bool, has_markup: bool) -> String {
    let mut lines = vec![
        "Use your image generation tool to create exactly ONE image, then reply with only the word DONE.".to_string(),
        "Do not run shell commands, do not read or write files, and do not ask questions.".to_string(),
    ];
    if input_count > 0 {
        lines.push(format!("The first {input_count} attached image(s) are reference/input images: edit or build on them as the request says."));
    }
    if has_markup {
        lines.push("One attached image is an annotation layer drawn by the user over the input image: follow its marks.".into());
    }
    if has_mask {
        lines.push("The LAST attached image is a mask: its transparent area marks the region to change; keep everything else as unchanged as possible.".into());
    }
    lines.push(String::new());
    lines.push("Request:".into());
    lines.push(prompt.to_string());
    lines.join("\n")
}

/// Arguments shared by both runs (codex.js:128-136): the user's config, rules
/// and MCP servers are not needed to draw a picture and make every run slower.
fn base_args(work: &Path, model: Option<&str>) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["exec", "--json", "--skip-git-repo-check", "--ephemeral", "--ignore-user-config", "--ignore-rules", "-s", "read-only", "-C"]
        .into_iter()
        .map(OsString::from)
        .collect();
    args.push(work.as_os_str().to_owned());
    args.push("-c".into());
    args.push("model_reasoning_effort=\"low\"".into());
    // `!/^gpt-image|^codex$/i.test(model)`: image model names are not chat models.
    if let Some(model) = model.map(js::trim).filter(|model| !model.is_empty()) {
        let lower = model.to_ascii_lowercase();
        if !lower.starts_with("gpt-image") && lower != "codex" {
            args.push("-m".into());
            args.push(model.into());
        }
    }
    args
}

/// A private temp folder (`gipg-codex-*`) removed off the async threads when dropped.
struct WorkDir(Option<tempfile::TempDir>);

impl WorkDir {
    async fn new() -> StudioResult<Self> {
        let dir = tokio::task::spawn_blocking(|| tempfile::Builder::new().prefix("gipg-codex-").tempdir())
            .await
            .map_err(|error| StudioError::new(format!("cannot create a temp folder: {error}")))??;
        Ok(Self(Some(dir)))
    }

    fn path(&self) -> &Path {
        self.0.as_ref().map_or_else(|| Path::new("."), |dir| dir.path())
    }
}

/// Remove a work folder. On Windows a process that is still being torn down
/// keeps its files (stdin, attached images) open for a moment, so failed
/// attempts are retried for about two seconds before giving up.
fn remove_work_dir(dir: tempfile::TempDir) {
    let path = dir.path().to_path_buf();
    if dir.close().is_ok() {
        return;
    }
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(200));
        match std::fs::remove_dir_all(&path) {
            Ok(()) => return,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => {}
        }
    }
    tracing::warn!("codex: could not remove the temp folder {}", path.display());
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => {
                    runtime.spawn_blocking(move || remove_work_dir(dir));
                }
                Err(_) => remove_work_dir(dir),
            }
        }
    }
}

/// A thread id is a folder name under `generated_images`: never a path.
fn safe_thread_id(thread_id: &str) -> bool {
    !thread_id.is_empty()
        && thread_id != "."
        && thread_id != ".."
        && thread_id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The most recently modified png/jpg/webp in `dir` (codex.js:192-207).
async fn newest_image(dir: &Path) -> Option<PathBuf> {
    let mut entries = tokio::fs::read_dir(dir).await.ok()?;
    let mut best: Option<(PathBuf, std::time::SystemTime)> = None;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if ![".png", ".jpg", ".jpeg", ".webp"].iter().any(|ext| name.ends_with(ext)) {
            continue;
        }
        let path = entry.path();
        let Ok(modified) = tokio::fs::metadata(&path).await.and_then(|meta| meta.modified()) else { continue };
        let newer = match &best {
            Some((_, time)) => modified > *time,
            None => true,
        };
        if newer {
            best = Some((path, modified));
        }
    }
    best.map(|(path, _)| path)
}

/// [`run_image`] with an explicit time limit (`runCodexImage`, codex.js:109-153).
pub async fn run_image_with_timeout(options: &CodexOptions, job: ImageJob, timeout: Duration, cancel: CancellationToken) -> StudioResult<Vec<u8>> {
    let work = WorkDir::new().await?;
    let mut attach = Vec::new();
    for (i, image) in job.images.iter().enumerate() {
        let file = work.path().join(format!("input-{}.png", i + 1));
        tokio::fs::write(&file, image).await?;
        attach.push(file);
    }
    if let Some(markup) = &job.markup {
        let file = work.path().join("markup.png");
        tokio::fs::write(&file, markup).await?;
        attach.push(file);
    }
    if let Some(mask) = &job.mask {
        let file = work.path().join("mask.png");
        tokio::fs::write(&file, mask).await?;
        attach.push(file);
    }
    let mut args = base_args(work.path(), job.model.as_deref());
    for file in &attach {
        args.push("-i".into());
        args.push(file.as_os_str().to_owned());
    }
    args.push("-".into());

    let instruction = build_instruction(&job.prompt, job.images.len(), job.mask.is_some(), job.markup.is_some());
    let outcome = runner::run(&options.bin, args, instruction, &options.codex_home, work.path(), timeout, &cancel).await?;

    if let Some(thread_id) = outcome.thread_id.as_deref().filter(|id| safe_thread_id(id)) {
        let dir = options.codex_home.join("generated_images").join(thread_id);
        if let Some(file) = newest_image(&dir).await {
            return Ok(tokio::fs::read(&file).await?);
        }
    }
    let reason = outcome
        .failure
        .or_else(|| outcome.last_message.filter(|message| !message.is_empty() && message != "DONE"))
        .or_else(|| Some(outcome.stderr_tail).filter(|tail| !tail.is_empty()))
        .unwrap_or_else(|| "Codex finished without producing an image".into());
    Err(StudioError::new(format!("Codex CLI: {reason}")))
}

/// Remove Markdown code fences like `raw.replace(/^```[a-z]*\n?|```$/gim, '')`.
fn strip_fences(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let is_line_break = |c: char| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}');
    let fence_at = |i: usize| i + 3 <= chars.len() && chars[i..i + 3] == ['`', '`', '`'];
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < chars.len() {
        let line_start = i == 0 || is_line_break(chars[i - 1]);
        if line_start && fence_at(i) {
            let mut j = i + 3;
            while j < chars.len() && chars[j].is_ascii_alphabetic() {
                j += 1;
            }
            if j < chars.len() && chars[j] == '\n' {
                j += 1;
            }
            i = j;
            continue;
        }
        if fence_at(i) && (i + 3 == chars.len() || is_line_break(chars[i + 3])) {
            i += 3;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// [`run_json`] with a model override and an explicit time limit
/// (`runCodexJson`, codex.js:160-190).
pub async fn run_json_job(options: &CodexOptions, job: JsonJob, timeout: Duration, cancel: CancellationToken) -> StudioResult<Value> {
    let work = WorkDir::new().await?;
    let mut args = base_args(work.path(), job.model.as_deref());
    for (i, image) in job.images.iter().enumerate() {
        let file = work.path().join(format!("image-{}.png", i + 1));
        tokio::fs::write(&file, image).await?;
        args.push("-i".into());
        args.push(file.into_os_string());
    }
    let schema_file = work.path().join("schema.json");
    let out_file = work.path().join("answer.json");
    tokio::fs::write(&schema_file, serde_json::to_string(&job.schema)?).await?;
    args.push("--output-schema".into());
    args.push(schema_file.into_os_string());
    args.push("-o".into());
    args.push(out_file.clone().into_os_string());
    args.push("-".into());
    let instruction = [
        "Do not run shell commands, do not read or write files, do not generate images and do not ask questions. Only look at the attached images and answer.",
        "",
        &job.prompt,
    ]
    .join("\n");
    let outcome = runner::run(&options.bin, args, instruction, &options.codex_home, work.path(), timeout, &cancel).await?;
    let written = tokio::fs::read(&out_file).await.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default();
    let raw = if written.is_empty() { outcome.last_message.clone().unwrap_or_default() } else { written };
    let cleaned = strip_fences(&raw);
    match serde_json::from_str::<Value>(js::trim(&cleaned)) {
        Ok(value) => Ok(value),
        Err(_) => {
            let reason = outcome
                .failure
                .or_else(|| Some(outcome.stderr_tail).filter(|tail| !tail.is_empty()))
                .unwrap_or_else(|| "the answer was not valid JSON".into());
            Err(StudioError::new(format!("Codex CLI: {reason}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instruction_matches_plugin() {
        assert_eq!(
            build_instruction("a red fox", 2, true, true),
            "Use your image generation tool to create exactly ONE image, then reply with only the word DONE.\n\
             Do not run shell commands, do not read or write files, and do not ask questions.\n\
             The first 2 attached image(s) are reference/input images: edit or build on them as the request says.\n\
             One attached image is an annotation layer drawn by the user over the input image: follow its marks.\n\
             The LAST attached image is a mask: its transparent area marks the region to change; keep everything else as unchanged as possible.\n\
             \n\
             Request:\n\
             a red fox"
        );
        assert_eq!(
            build_instruction("x", 0, false, false),
            "Use your image generation tool to create exactly ONE image, then reply with only the word DONE.\nDo not run shell commands, do not read or write files, and do not ask questions.\n\nRequest:\nx"
        );
    }

    #[test]
    fn model_flag_skips_image_models() {
        let has_m = |model: &str| base_args(Path::new("/w"), Some(model)).iter().any(|arg| arg == "-m");
        assert!(!has_m("gpt-image-1"));
        assert!(!has_m(" GPT-Image-2 "));
        assert!(!has_m("Codex"));
        assert!(!has_m("  "));
        assert!(has_m("codex-mini"));
        assert!(has_m("gpt-5"));
        let args = base_args(Path::new("/w"), Some(" gpt-5 "));
        assert_eq!(args.last().map(|arg| arg.to_string_lossy().to_string()), Some("gpt-5".into()));
        // `model.trim()` is JavaScript's: U+FEFF is white space, U+0085 is not.
        let args = base_args(Path::new("/w"), Some("\u{feff}gpt-5\u{3000}"));
        assert_eq!(args.last().map(|arg| arg.to_string_lossy().to_string()), Some("gpt-5".into()));
        let args = base_args(Path::new("/w"), Some("gpt-5\u{85}"));
        assert_eq!(args.last().map(|arg| arg.to_string_lossy().to_string()), Some("gpt-5\u{85}".into()));
        assert!(!has_m("\u{feff}"));
    }

    #[test]
    fn fences_are_stripped_like_the_regex() {
        assert_eq!(strip_fences("```json\n{\"a\":1}\n```"), "{\"a\":1}\n");
        assert_eq!(strip_fences("```JSON{\"a\":1}```"), "{\"a\":1}");
        assert_eq!(strip_fences("x```y"), "x```y");
        assert_eq!(strip_fences("a\n```\nb```\nc"), "a\nb\nc");
    }

    /// `strip_fences` + `trim` against the plugin's regex
    /// (fixtures from `scripts/golden/vision-fences.mjs`).
    #[test]
    fn fences_match_the_plugin_regex() {
        let text = include_str!("../tests/fixtures/fences.json");
        let fixtures: Value = serde_json::from_str(text).expect("fences.json");
        assert_eq!(fixtures["regex"], "/^```[a-z]*\\n?|```$/gim");
        let cases = fixtures["cases"].as_array().expect("cases");
        assert!(cases.len() > 100);
        for case in cases {
            let input = case["input"].as_str().expect("input");
            let want = case["output"].as_str().expect("output");
            assert_eq!(js::trim(&strip_fences(input)), want, "input {input:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn work_dir_removal_retries_while_files_are_busy() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::Builder::new().prefix("gipg-codex-test-").tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let locked = path.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("prompt.txt"), "x").unwrap();
        // Read-only folder: its file cannot be removed until it is unlocked.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        let unlock = std::thread::spawn({
            let locked = locked.clone();
            move || {
                std::thread::sleep(Duration::from_millis(500));
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
        });
        remove_work_dir(dir);
        unlock.join().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn thread_ids_must_be_plain_names() {
        assert!(safe_thread_id("019a-uuid_1.x"));
        assert!(!safe_thread_id(".."));
        assert!(!safe_thread_id("../etc"));
        assert!(!safe_thread_id("a/b"));
        assert!(!safe_thread_id(""));
    }
}
