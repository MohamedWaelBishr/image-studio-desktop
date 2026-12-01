//! PDF text extraction (the engine behind `pdfText`, importer.js:116).
//!
//! The plugin ran poppler's `pdftotext` as a child process, so a hostile or
//! broken PDF could at worst make that process fail. This port reads PDFs
//! with the pure-Rust `pdf-extract` crate, which recurses without limits
//! (a page whose `/Parent` chain loops, or a form XObject that draws itself,
//! overflows the stack and aborts the whole process) and decompresses
//! streams without a size cap. Two layers keep the app alive:
//!
//! 1. **A worker process.** When the executable calls [`pdf_worker_entry`]
//!    first thing in `main()`, every PDF is read by a copy of the executable
//!    started in worker mode. A crash, a runaway allocation or an endless loop
//!    then only ends that process, and a timeout or cancel kills it, exactly
//!    like the plugin's `pdftotext`.
//! 2. **A sanitizer** ([`sanitize`]) that runs before `pdf-extract`, in the
//!    worker and in-process alike: it cuts `/Parent` cycles and over-deep
//!    chains, and removes `Do` operators that would recurse into a cycle, nest
//!    deeper than [`MAX_FORM_DEPTH`] or exceed a total work budget.
//!
//! Without the worker (tests, or an executable that never called
//! [`pdf_worker_entry`]) extraction runs on a dedicated thread with a large
//! stack. That thread cannot be killed: on timeout or cancel the caller gets
//! its answer at once and the thread's result is discarded when it ends.

use crate::cleanup::{kill_and_wait, CleanupGuard};
use crate::jsstr::js_trim;
use pdf_extract::content::Content;
use pdf_extract::{Dictionary, Document, Object, ObjectId, Stream};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::Duration;
use studio_core::util::random_hex;
use studio_core::{CancellationToken, StudioError, StudioResult};
use tokio::io::AsyncReadExt;

/// Environment variable naming the PDF a worker process reads.
const WORKER_IN: &str = "STUDIO_PDF_WORKER_IN";
/// Environment variable naming the file a worker process writes the text to.
const WORKER_OUT: &str = "STUDIO_PDF_WORKER_OUT";
/// Exit code of a worker that reports a readable error on stderr.
const WORKER_FAILED: i32 = 2;
/// Stack for the extraction thread (the sanitizer bounds the recursion; this
/// leaves a wide margin for debug builds and deep font/CMap structures).
const EXTRACT_STACK_BYTES: usize = 64 * 1024 * 1024;
/// Longest `/Parent` chain followed when looking up inherited page attributes.
pub(crate) const MAX_PARENT_DEPTH: usize = 64;
/// Deepest nesting of form XObjects drawn inside one another.
pub(crate) const MAX_FORM_DEPTH: usize = 16;
/// Form XObject invocations allowed in one document (stops "billion laughs"
/// documents where each form draws the next one many times).
pub(crate) const MAX_FORM_CALLS: usize = 100_000;
/// Content bytes processed through form XObjects in one document.
pub(crate) const MAX_FORM_BYTES: usize = 256 * 1024 * 1024;
/// Detail used when the reader crashed instead of reporting an error.
const READER_STOPPED: &str = "the PDF reader stopped on this file";

/// How to start a worker process.
#[derive(Debug, Clone)]
pub(crate) struct WorkerCommand {
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<OsString>,
    pub(crate) envs: Vec<(OsString, OsString)>,
}

/// Set by [`pdf_worker_entry`]: the executable can run as a PDF worker.
static WORKER: OnceLock<WorkerCommand> = OnceLock::new();

/// Call this first thing in `main()`, before any other start-up work (in
/// particular before single-instance checks or opening windows).
///
/// When the process was started as a PDF worker it reads the PDF, writes the
/// text and exits without returning. Otherwise it records that this
/// executable can serve as its own PDF worker and returns at once; from then
/// on PDFs are read in a separate, killable process.
pub fn pdf_worker_entry() {
    if let Some(code) = run_worker_if_requested() {
        std::process::exit(code);
    }
    match std::env::current_exe() {
        Ok(program) => {
            let _ = WORKER.set(WorkerCommand { program, args: Vec::new(), envs: Vec::new() });
        }
        Err(error) => tracing::warn!("PDF worker unavailable (cannot locate this executable): {error}"),
    }
}

/// Worker mode: when the worker variables are set, extract the text and
/// return the exit code; `None` in a normal start.
pub(crate) fn run_worker_if_requested() -> Option<i32> {
    let input = std::env::var_os(WORKER_IN)?;
    let output = std::env::var_os(WORKER_OUT)?;
    // Panics are reported as a short message, not a backtrace on stderr.
    std::panic::set_hook(Box::new(|_| {}));
    let result = std::fs::read(&input).map_err(|error| error.to_string()).and_then(extract_on_big_stack);
    let code = match result.and_then(|text| std::fs::write(&output, text).map_err(|error| error.to_string())) {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("{message}");
            WORKER_FAILED
        }
    };
    Some(code)
}

/// The 422 error for a PDF that cannot be read (the plugin's message named
/// `pdftotext`; the detail is the last line of the reader's error).
pub(crate) fn unreadable(detail: &str) -> StudioError {
    let detail = js_trim(detail).lines().last().unwrap_or_default();
    if detail.is_empty() {
        StudioError::status(422, "The PDF could not be read")
    } else {
        StudioError::status(422, format!("The PDF could not be read: {detail}"))
    }
}

fn took_too_long(timeout: Duration) -> StudioError {
    unreadable(&format!("reading it took longer than {} s", timeout.as_secs()))
}

/// The raw text of a PDF, read in a worker process when one is available.
pub(crate) async fn extract(bytes: Vec<u8>, cancel: &CancellationToken, timeout: Duration) -> StudioResult<String> {
    match WORKER.get() {
        Some(worker) => extract_in_worker(worker, bytes, cancel, timeout).await,
        None => extract_in_thread(bytes, cancel, timeout).await,
    }
}

/// Extract on a dedicated thread with a large stack; panics become errors.
pub(crate) async fn extract_in_thread(bytes: Vec<u8>, cancel: &CancellationToken, timeout: Duration) -> StudioResult<String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("pdf-extract".into())
        .stack_size(EXTRACT_STACK_BYTES)
        .spawn(move || {
            let _ = sender.send(extract_text(&bytes));
        })
        .map_err(|error| StudioError::new(format!("cannot start the PDF reader: {error}")))?;
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(StudioError::cancelled()),
        result = tokio::time::timeout(timeout, receiver) => match result {
            Err(_) => Err(took_too_long(timeout)),
            // The sender is gone without an answer: the thread died.
            Ok(Err(_)) => Err(unreadable(READER_STOPPED)),
            Ok(Ok(Err(message))) => Err(unreadable(&message)),
            Ok(Ok(Ok(text))) => Ok(text),
        },
    }
}

/// [`extract_text`] on a thread with [`EXTRACT_STACK_BYTES`] of stack (blocking).
fn extract_on_big_stack(bytes: Vec<u8>) -> Result<String, String> {
    std::thread::Builder::new()
        .name("pdf-extract".into())
        .stack_size(EXTRACT_STACK_BYTES)
        .spawn(move || extract_text(&bytes))
        .map_err(|error| error.to_string())?
        .join()
        .unwrap_or_else(|_| Err(READER_STOPPED.to_owned()))
}

/// Load, sanitize and extract (blocking). Panics inside the reader are caught.
pub(crate) fn extract_text(bytes: &[u8]) -> Result<String, String> {
    std::panic::catch_unwind(|| -> Result<String, String> {
        let mut doc = Document::load_mem(bytes).map_err(|error| error.to_string())?;
        if doc.is_encrypted() {
            doc.decrypt("").map_err(|error| error.to_string())?;
        }
        sanitize(&mut doc);
        let mut text = String::new();
        pdf_extract::output_doc(&doc, &mut pdf_extract::PlainTextOutput::new(&mut text))
            .map_err(|error| error.to_string())?;
        Ok(text)
    })
    .unwrap_or_else(|_| Err(READER_STOPPED.to_owned()))
}

/// Read the PDF in a worker process (see the module docs).
async fn extract_in_worker(
    worker: &WorkerCommand,
    bytes: Vec<u8>,
    cancel: &CancellationToken,
    timeout: Duration,
) -> StudioResult<String> {
    let dir = std::env::temp_dir().join(format!("gipg-pdf-{}", random_hex(6)));
    tokio::fs::create_dir_all(&dir).await?;
    let guard = CleanupGuard::new(&dir);
    let input = dir.join("in.pdf");
    let output = dir.join("out.txt");
    let result = async {
        tokio::fs::write(&input, &bytes).await?;
        let mut command = tokio::process::Command::new(&worker.program);
        command
            .args(&worker.args)
            .envs(worker.envs.iter().map(|(key, value)| (key, value)))
            .env(WORKER_IN, &input)
            .env(WORKER_OUT, &output)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let spawned = {
            let _guard = studio_core::process::spawn_lock();
            command.spawn()
        };
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                tracing::warn!("cannot start the PDF worker ({error}); reading the PDF in this process");
                return extract_in_thread(bytes, cancel, timeout).await;
            }
        };
        drop(bytes);
        let mut stderr = child.stderr.take();
        let work = async {
            let mut errors = Vec::new();
            if let Some(stderr) = stderr.as_mut() {
                let _ = stderr.take(64 * 1024).read_to_end(&mut errors).await;
            }
            (child.wait().await, errors)
        };
        enum Outcome {
            Exited(std::io::Result<std::process::ExitStatus>, Vec<u8>),
            Cancelled,
            TimedOut,
        }
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => Outcome::Cancelled,
            result = tokio::time::timeout(timeout, work) => match result {
                Ok((status, errors)) => Outcome::Exited(status, errors),
                Err(_) => Outcome::TimedOut,
            },
        };
        match outcome {
            Outcome::Cancelled => {
                kill_and_wait(&mut child).await;
                Err(StudioError::cancelled())
            }
            Outcome::TimedOut => {
                kill_and_wait(&mut child).await;
                Err(took_too_long(timeout))
            }
            Outcome::Exited(Err(error), _) => Err(error.into()),
            Outcome::Exited(Ok(status), _) if status.success() => {
                let text = tokio::fs::read(&output).await?;
                Ok(String::from_utf8_lossy(&text).into_owned())
            }
            Outcome::Exited(Ok(status), errors) if status.code() == Some(WORKER_FAILED) => {
                Err(unreadable(&String::from_utf8_lossy(&errors)))
            }
            Outcome::Exited(Ok(status), _) => {
                tracing::warn!("the PDF worker ended with {status}");
                Err(unreadable(READER_STOPPED))
            }
        }
    }
    .await;
    guard.cleanup().await;
    result
}

// ---------------------------------------------------------------------------
// Sanitizer
// ---------------------------------------------------------------------------

/// Make `doc` safe for `pdf-extract`: no endless or over-deep recursion.
///
/// * `/Parent` links of pages and page-tree nodes that close a cycle or go
///   deeper than [`MAX_PARENT_DEPTH`] are removed (pdf-extract follows them
///   recursively to find inherited `/Resources` and `/MediaBox`).
/// * `Do` operators are simulated the way pdf-extract runs them (same
///   resource lookups); an operator that would re-enter a form already being
///   drawn, nest deeper than [`MAX_FORM_DEPTH`], or go past
///   [`MAX_FORM_CALLS`] / [`MAX_FORM_BYTES`] is removed from its content
///   stream (that one operator, wherever the stream is drawn; removing only
///   ever lowers the work, so the real run stays within the simulated
///   limits). Ordinary documents are left untouched.
pub(crate) fn sanitize(doc: &mut Document) {
    let pages: Vec<ObjectId> = doc.get_pages().into_values().collect();
    cut_parent_chains(doc, &pages);
    let cuts = {
        let mut walk = FormWalk::new(doc);
        for &page in &pages {
            walk.walk_page(page);
        }
        walk.cuts
    };
    for (owner, positions) in cuts {
        remove_do_operators(doc, owner, &positions);
    }
}

fn cut_parent_chains(doc: &mut Document, pages: &[ObjectId]) {
    let mut cuts = HashSet::new();
    for &page in pages {
        let mut seen = HashSet::from([page]);
        let mut current = page;
        while let Ok(node) = doc.get_dictionary(current) {
            let Some(parent) = node.get(b"Parent").and_then(Object::as_reference).ok() else { break };
            if cuts.contains(&current) || doc.get_dictionary(parent).is_err() {
                break;
            }
            if seen.contains(&parent) || seen.len() > MAX_PARENT_DEPTH {
                cuts.insert(current);
                break;
            }
            seen.insert(parent);
            current = parent;
        }
    }
    for id in cuts {
        tracing::debug!("pdf: removing the /Parent link of {id:?} (cycle or too deep)");
        if let Ok(node) = doc.get_object_mut(id).and_then(Object::as_dict_mut) {
            node.remove(b"Parent");
        }
    }
}

/// A content stream that `Do` operators can be removed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Owner {
    /// The (concatenated) contents of a page.
    Page(ObjectId),
    /// A form XObject (or any stream pdf-extract would run as one).
    Form(ObjectId),
}

/// The `Do` operators of a content stream (their operand name, when it is
/// one), in order, and the stream's length.
#[derive(Debug, Default)]
struct Calls {
    names: Vec<Option<Vec<u8>>>,
    bytes: usize,
}

/// Simulates pdf-extract's `Do` recursion to find the operators to remove.
struct FormWalk<'d> {
    doc: &'d Document,
    streams: HashMap<ObjectId, Rc<Calls>>,
    /// (form, resources) pairs being drawn, outermost first.
    path: Vec<(ObjectId, usize)>,
    calls: usize,
    bytes: usize,
    /// Positions (among the `Do` operators of the owner) to remove.
    cuts: HashMap<Owner, HashSet<usize>>,
}

/// One-level dereference (`maybe_deref` in pdf-extract).
fn deref<'d>(doc: &'d Document, object: &'d Object) -> Option<&'d Object> {
    match object {
        Object::Reference(id) => doc.get_object(*id).ok(),
        other => Some(other),
    }
}

/// `get::<&Dictionary>(doc, dict, key)` in pdf-extract.
fn dict_entry<'d>(doc: &'d Document, dict: &'d Dictionary, key: &[u8]) -> Option<&'d Dictionary> {
    dict.get(key).ok().and_then(|object| deref(doc, object)).and_then(|object| object.as_dict().ok())
}

/// `get_contents(stream)` in pdf-extract: decompressed when possible.
fn stream_contents(stream: &Stream) -> Vec<u8> {
    if stream.filters().is_ok() {
        stream.decompressed_content().unwrap_or_else(|_| stream.content.clone())
    } else {
        stream.content.clone()
    }
}

/// The operand names of the `Do` operators in `content`, in order.
fn do_names(content: &[u8]) -> Vec<Option<Vec<u8>>> {
    let Ok(content) = Content::decode(content) else { return Vec::new() };
    content
        .operations
        .iter()
        .filter(|operation| operation.operator == "Do")
        .map(|operation| operation.operands.first().and_then(|name| name.as_name().ok()).map(<[u8]>::to_vec))
        .collect()
}

impl<'d> FormWalk<'d> {
    fn new(doc: &'d Document) -> Self {
        Self { doc, streams: HashMap::new(), path: Vec::new(), calls: 0, bytes: 0, cuts: HashMap::new() }
    }

    /// `get_inherited(page, "Resources")` with the (already cut) parent chain.
    fn page_resources(&self, page: ObjectId) -> Option<&'d Dictionary> {
        let mut node = self.doc.get_dictionary(page).ok()?;
        for _ in 0..=MAX_PARENT_DEPTH + 1 {
            if let Some(resources) = dict_entry(self.doc, node, b"Resources") {
                return Some(resources);
            }
            let parent = node.get(b"Parent").and_then(Object::as_reference).ok()?;
            node = self.doc.get_dictionary(parent).ok()?;
        }
        None
    }

    fn walk_page(&mut self, page: ObjectId) {
        let Ok(content) = self.doc.get_page_content(page) else { return };
        let calls = Calls { names: do_names(&content), bytes: content.len() };
        if calls.names.is_empty() {
            return;
        }
        let empty = Dictionary::new();
        match self.page_resources(page) {
            Some(resources) => self.walk(Owner::Page(page), &calls, resources),
            // No resources: pdf-extract fails on the first `Do` anyway.
            None => self.walk(Owner::Page(page), &calls, &empty),
        }
    }

    fn form_calls(&mut self, id: ObjectId, stream: &Stream) -> Rc<Calls> {
        self.streams
            .entry(id)
            .or_insert_with(|| {
                let content = stream_contents(stream);
                Rc::new(Calls { names: do_names(&content), bytes: content.len() })
            })
            .clone()
    }

    fn walk<'r>(&mut self, owner: Owner, calls: &Calls, resources: &'r Dictionary)
    where
        'd: 'r,
    {
        let doc: &'d Document = self.doc;
        for (position, name) in calls.names.iter().enumerate() {
            let Some(name) = name else { continue };
            if self.cuts.get(&owner).is_some_and(|cut| cut.contains(&position)) {
                continue;
            }
            // The lookups pdf-extract makes; where they fail it stops with an error.
            let Some(xobjects) = dict_entry(doc, resources, b"XObject") else { continue };
            let Some(Object::Reference(id)) = xobjects.get(name).ok() else { continue };
            let Some(stream) = doc.get_object(*id).ok().and_then(|object| object.as_stream().ok()) else { continue };
            let inner: &'r Dictionary = stream
                .dict
                .get(b"Resources")
                .ok()
                .and_then(|object| deref(doc, object))
                .and_then(|object| object.as_dict().ok())
                .unwrap_or(resources);
            let key = (*id, std::ptr::from_ref(inner) as usize);
            let form = self.form_calls(*id, stream);
            let over_budget = self.calls >= MAX_FORM_CALLS || self.bytes.saturating_add(form.bytes) > MAX_FORM_BYTES;
            if self.path.contains(&key) || self.path.len() >= MAX_FORM_DEPTH || over_budget {
                tracing::debug!("pdf: removing `Do` of {:?} in {owner:?} (cycle, depth or budget)", String::from_utf8_lossy(name));
                self.cuts.entry(owner).or_default().insert(position);
                continue;
            }
            self.calls += 1;
            self.bytes += form.bytes;
            self.path.push(key);
            self.walk(Owner::Form(*id), &form, inner);
            self.path.pop();
        }
    }
}

/// `content` without the `Do` operators at `positions` (counted among the
/// `Do` operators only).
fn without_do(content: &[u8], positions: &HashSet<usize>) -> Option<Vec<u8>> {
    let mut decoded = Content::decode(content).ok()?;
    let mut position = 0;
    decoded.operations.retain(|operation| {
        if operation.operator != "Do" {
            return true;
        }
        position += 1;
        !positions.contains(&(position - 1))
    });
    decoded.encode().ok()
}

fn remove_do_operators(doc: &mut Document, owner: Owner, positions: &HashSet<usize>) {
    match owner {
        Owner::Form(id) => {
            let Ok(stream) = doc.get_object_mut(id).and_then(Object::as_stream_mut) else { return };
            match without_do(&stream_contents(stream), positions) {
                Some(content) => stream.set_plain_content(content),
                // Cannot rewrite it: drop its drawing entirely.
                None => stream.set_plain_content(Vec::new()),
            }
        }
        Owner::Page(id) => {
            let Ok(content) = doc.get_page_content(id) else { return };
            let content = without_do(&content, positions).unwrap_or_default();
            let stream = doc.add_object(Object::Stream(Stream::new(Dictionary::new(), content)));
            if let Ok(page) = doc.get_object_mut(id).and_then(Object::as_dict_mut) {
                page.set("Contents", Object::Reference(stream));
            }
        }
    }
}

#[cfg(test)]
mod tests;
