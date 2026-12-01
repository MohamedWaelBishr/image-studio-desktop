//! Remove temporary files and folders even when the future that made them is
//! dropped (axum drops a handler when the client disconnects).

use std::path::{Path, PathBuf};

/// Deletes a file or folder when dropped, unless [`CleanupGuard::disarm`]ed.
///
/// Deletion on drop runs on tokio's blocking pool when a runtime is available,
/// so dropping the guard never blocks an async worker thread.
#[derive(Debug)]
pub(crate) struct CleanupGuard {
    path: Option<PathBuf>,
}

impl CleanupGuard {
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: Some(path.into()) }
    }

    pub(crate) fn path(&self) -> &Path {
        self.path.as_deref().unwrap_or_else(|| Path::new(""))
    }

    /// Keep the path: it is no longer deleted on drop.
    pub(crate) fn disarm(&mut self) {
        self.path = None;
    }

    /// Delete now and wait for it (errors are ignored, like `rm -f`).
    pub(crate) async fn cleanup(mut self) {
        if let Some(path) = self.path.take() {
            let _ = tokio::task::spawn_blocking(move || remove_any(&path)).await;
        }
    }
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        let Some(path) = self.path.take() else { return };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(move || remove_any(&path));
            }
            Err(_) => remove_any(&path),
        }
    }
}

/// Attempts made by [`remove_any`] before it gives up.
const REMOVE_ATTEMPTS: u32 = 8;

/// Remove a file or a folder tree, ignoring errors (blocking).
///
/// On Windows a file cannot be deleted while a handle to it is open, and a
/// handle can outlive its owner for a moment (tokio closes a `File` after its
/// last background write; a killed process lets go of its files as it exits).
/// So a failed removal is retried a few times with short pauses (under a
/// second in all) before it is given up.
pub(crate) fn remove_any(path: &Path) {
    for attempt in 1..=REMOVE_ATTEMPTS {
        let result = match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
            Ok(_) => std::fs::remove_file(path),
            Err(_) => return,
        };
        match result {
            Ok(()) => return,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) if attempt == REMOVE_ATTEMPTS => {
                tracing::warn!("cannot remove {}: {error}", path.display());
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(25 * u64::from(attempt))),
        }
    }
}

/// Kill a child process and wait (at most 5 s) until it has exited, so the
/// files it had open can be removed.
pub(crate) async fn kill_and_wait(child: &mut tokio::process::Child) {
    let _ = child.start_kill();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn guards_remove_files_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file.part");
        std::fs::write(&file, b"x").unwrap();
        CleanupGuard::new(&file).cleanup().await;
        assert!(!file.exists());

        let tree = dir.path().join("tree");
        std::fs::create_dir_all(tree.join("a/b")).unwrap();
        std::fs::write(tree.join("a/b/c"), b"x").unwrap();
        drop(CleanupGuard::new(&tree));
        for _ in 0..100 {
            if !tree.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!tree.exists(), "dropping the guard removes the folder");

        let mut kept = CleanupGuard::new(dir.path().join("missing"));
        kept.disarm();
        remove_any(&dir.path().join("missing"));
    }
}
