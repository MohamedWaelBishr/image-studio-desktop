//! Downloads started by the web app (`<a download>`, blob URLs, backup zips).
//!
//! Every download lands in the user's Downloads folder under the name the page
//! suggested, made safe for the file system and unique (`name (1).png`, ...), so
//! nothing is ever overwritten. WebKit does not report the final path when a
//! download finishes (macOS), so the path chosen at request time is remembered
//! per URL and handed back on completion, together with a small numeric id the
//! shell page uses to ask for "Show in folder" (see `/__host/reveal/<id>`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// Finished downloads remembered for "Show in folder" (oldest dropped first).
const REMEMBER_FINISHED: usize = 200;
/// Longest file name we create, in UTF-8 bytes. APFS allows 255 bytes and NTFS
/// 255 UTF-16 units (never more than the UTF-8 byte count), so this leaves room
/// for a ` (9999)` or timestamp suffix from [`unique_path`].
const MAX_NAME_BYTES: usize = 200;
/// Longer "extensions" (`a.<400 chars>`) are treated as part of the name.
const MAX_EXTENSION_BYTES: usize = 16;
/// Fallback when the page suggests no usable name.
const FALLBACK_NAME: &str = "download";

/// A download that was started and has not finished yet.
#[derive(Debug, Clone)]
struct Pending {
    id: u64,
    path: PathBuf,
}

#[derive(Debug, Default)]
struct Inner {
    next_id: u64,
    /// Requested downloads by URL, in request order (the same URL can be in flight twice).
    pending: HashMap<String, VecDeque<Pending>>,
    /// Paths handed out but not finished yet, so two simultaneous downloads of
    /// `image.png` never get the same target.
    reserved: HashSet<PathBuf>,
    /// Finished downloads by id, for "Show in folder".
    finished: HashMap<u64, PathBuf>,
    finished_order: VecDeque<u64>,
}

/// A finished download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    pub id: u64,
    pub path: PathBuf,
}

/// Book-keeping for in-flight and finished downloads. Shared by every window.
#[derive(Debug, Default)]
pub struct Downloads {
    inner: Mutex<Inner>,
}

impl Downloads {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic while holding the lock cannot leave the maps inconsistent in a
        // way that matters here, so keep going with the data.
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Choose where a download of `url` goes: `dir/<suggested name>`, sanitized
    /// and made unique. Returns the download id and the target path.
    pub fn begin(&self, url: &str, suggested: &str, dir: &Path) -> (u64, PathBuf) {
        let mut inner = self.lock();
        let name = sanitize_file_name(suggested);
        let path = {
            let reserved = &inner.reserved;
            unique_path(dir, &name, |candidate| reserved.contains(candidate) || candidate.exists())
        };
        let id = inner.next_id;
        inner.next_id += 1;
        inner.reserved.insert(path.clone());
        inner.pending.entry(url.to_owned()).or_default().push_back(Pending { id, path: path.clone() });
        (id, path)
    }

    /// Record that the oldest pending download of `url` finished. `reported` is
    /// the path the web view reports, when it reports one (Windows); otherwise
    /// the path chosen in [`Downloads::begin`] is used. `None` when the URL was
    /// never seen (the request was handled elsewhere).
    pub fn finish(&self, url: &str, reported: Option<PathBuf>, success: bool) -> Option<Finished> {
        let mut inner = self.lock();
        let pending = {
            let queue = inner.pending.get_mut(url)?;
            let pending = queue.pop_front();
            if queue.is_empty() {
                inner.pending.remove(url);
            }
            pending?
        };
        inner.reserved.remove(&pending.path);
        let path = reported.filter(|path| !path.as_os_str().is_empty()).unwrap_or(pending.path);
        if success {
            inner.finished.insert(pending.id, path.clone());
            inner.finished_order.push_back(pending.id);
            while inner.finished_order.len() > REMEMBER_FINISHED {
                if let Some(old) = inner.finished_order.pop_front() {
                    inner.finished.remove(&old);
                }
            }
        }
        Some(Finished { id: pending.id, path })
    }

    /// Path of a finished download, for "Show in folder".
    pub fn path_of(&self, id: u64) -> Option<PathBuf> {
        self.lock().finished.get(&id).cloned()
    }
}

/// The folder downloads go to: the user's Downloads folder, else their home folder.
pub fn downloads_dir() -> PathBuf {
    dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(std::env::temp_dir)
}

/// Turn a page-suggested name into a safe single file name on macOS and Windows:
/// only the last path component, no control or reserved characters, no
/// leading/trailing dots or spaces, not a Windows device name, bounded length.
pub fn sanitize_file_name(raw: &str) -> String {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = last
        .chars()
        .map(|c| if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') { '_' } else { c })
        .collect();
    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let mut name = if trimmed.is_empty() { FALLBACK_NAME.to_owned() } else { trimmed.to_owned() };

    let (stem, _) = split_extension(&name);
    let device = stem.split('.').next().unwrap_or_default().to_ascii_uppercase();
    let is_device = matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || (device.len() == 4
            && (device.starts_with("COM") || device.starts_with("LPT"))
            && device.as_bytes()[3].is_ascii_digit());
    if is_device {
        name = format!("_{name}");
    }

    if name.len() > MAX_NAME_BYTES {
        let (stem, ext) = split_extension(&name);
        let ext = if ext.len() <= MAX_EXTENSION_BYTES { ext } else { "" };
        let stem = if ext.is_empty() { name.as_str() } else { stem };
        name = format!("{}{ext}", truncate_bytes(stem, MAX_NAME_BYTES - ext.len()));
    }
    name
}

/// The longest prefix of `text` that is at most `max` bytes and ends on a char boundary.
fn truncate_bytes(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// `("photo", ".png")` for `photo.png`; `("archive.tar", ".gz")` for `archive.tar.gz`;
/// `("README", "")` without an extension. A leading dot is not an extension.
fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(at) if at > 0 && at + 1 < name.len() => (&name[..at], &name[at..]),
        _ => (name, ""),
    }
}

/// `dir/name`, or `dir/name (1).ext`, `dir/name (2).ext`, ... — the first one
/// for which `taken` is false.
pub fn unique_path(dir: &Path, name: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let first = dir.join(name);
    if !taken(&first) {
        return first;
    }
    let (stem, ext) = split_extension(name);
    for counter in 1..10_000u32 {
        let candidate = dir.join(format!("{stem} ({counter}){ext}"));
        if !taken(&candidate) {
            return candidate;
        }
    }
    // Ten thousand copies of one name: fall back to a timestamp.
    dir.join(format!("{stem} ({}){ext}", studio_core::util::unix_millis()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_names() {
        assert_eq!(sanitize_file_name("photo.png"), "photo.png");
        assert_eq!(sanitize_file_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_file_name("C:\\Windows\\evil.exe"), "evil.exe");
        assert_eq!(sanitize_file_name("a:b*c?.png"), "a_b_c_.png");
        assert_eq!(sanitize_file_name("  .hidden.  "), "hidden");
        assert_eq!(sanitize_file_name(""), "download");
        assert_eq!(sanitize_file_name("..."), "download");
        assert_eq!(sanitize_file_name("con.txt"), "_con.txt");
        assert_eq!(sanitize_file_name("LPT1"), "_LPT1");
        assert_eq!(sanitize_file_name("console.txt"), "console.txt");
        assert_eq!(sanitize_file_name("line\nbreak.png"), "line_break.png");
        let long = format!("{}.png", "x".repeat(400));
        let cut = sanitize_file_name(&long);
        assert_eq!(cut.len(), MAX_NAME_BYTES);
        assert!(cut.ends_with(".png"));
    }

    #[test]
    fn long_names_fit_the_file_system_in_bytes() {
        // APFS allows 255 UTF-8 bytes per name: 180 CJK characters are 540 bytes.
        let cjk = format!("{}.png", "图".repeat(300));
        let cut = sanitize_file_name(&cjk);
        assert!(cut.len() <= MAX_NAME_BYTES, "{} bytes", cut.len());
        assert!(cut.ends_with(".png"));
        assert!(cut.starts_with('图'));

        let emoji = "🎨".repeat(100);
        let cut = sanitize_file_name(&emoji);
        assert!(cut.len() <= MAX_NAME_BYTES && !cut.is_empty());

        // A unique suffix and the timestamp fallback still fit in 255 bytes.
        let longest = format!("{} (9999).png", cut.trim_end_matches(".png"));
        assert!(longest.len() <= 255);
    }

    #[test]
    fn an_overlong_extension_is_not_kept_whole() {
        let name = format!("a.{}", "x".repeat(400));
        let cut = sanitize_file_name(&name);
        assert!(cut.len() <= MAX_NAME_BYTES, "{} bytes", cut.len());
        assert!(cut.starts_with("a."));
    }

    #[test]
    fn console_devices_are_reserved_too() {
        assert_eq!(sanitize_file_name("CONIN$"), "_CONIN$");
        assert_eq!(sanitize_file_name("conout$.txt"), "_conout$.txt");
        assert_eq!(sanitize_file_name("COM0"), "_COM0");
    }

    #[test]
    fn unique_names_keep_the_extension() {
        let dir = Path::new("/d");
        let taken = |set: &'static [&'static str]| move |p: &Path| set.iter().any(|s| Path::new(s) == p);
        assert_eq!(unique_path(dir, "a.png", taken(&[])), dir.join("a.png"));
        assert_eq!(unique_path(dir, "a.png", taken(&["/d/a.png"])), dir.join("a (1).png"));
        assert_eq!(unique_path(dir, "a.png", taken(&["/d/a.png", "/d/a (1).png"])), dir.join("a (2).png"));
        assert_eq!(unique_path(dir, "b.tar.gz", taken(&["/d/b.tar.gz"])), dir.join("b.tar (1).gz"));
        assert_eq!(unique_path(dir, "README", taken(&["/d/README"])), dir.join("README (1)"));
    }

    #[test]
    fn tracks_downloads_and_never_reuses_a_reserved_path() {
        let temp = tempfile::tempdir().expect("temp dir");
        let downloads = Downloads::default();
        let (first, a) = downloads.begin("blob:x/1", "image.png", temp.path());
        let (second, b) = downloads.begin("blob:x/2", "image.png", temp.path());
        assert_ne!(first, second);
        assert_eq!(a, temp.path().join("image.png"));
        assert_eq!(b, temp.path().join("image (1).png"));

        // An existing file is skipped too.
        std::fs::write(temp.path().join("other.zip"), b"x").expect("write");
        let (_, c) = downloads.begin("http://h/other", "other.zip", temp.path());
        assert_eq!(c, temp.path().join("other (1).zip"));

        let done = downloads.finish("blob:x/2", None, true).expect("known url");
        assert_eq!(done, Finished { id: second, path: b.clone() });
        assert_eq!(downloads.path_of(second), Some(b));
        assert!(downloads.finish("blob:x/2", None, true).is_none());

        let reported = temp.path().join("renamed.png");
        let done = downloads.finish("blob:x/1", Some(reported.clone()), true).expect("known url");
        assert_eq!(done.path, reported);

        let failed = downloads.finish("http://h/other", None, false).expect("known url");
        assert_eq!(downloads.path_of(failed.id), None);
        assert!(downloads.finish("never-seen", None, true).is_none());
    }
}
