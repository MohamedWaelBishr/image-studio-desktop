//! Process-wide helpers for starting child processes.

/// Held while any crate spawns a child process.
///
/// On macOS, std creates a child's stdio pipes with `pipe()` and sets
/// close-on-exec right after. A process forked by another thread in that gap
/// inherits the pipe and keeps it open, so a reader waiting for EOF stalls
/// until the unrelated process exits. Every spawn in the app (Codex CLI, the
/// upscaler, the PDF worker) takes this one lock, which closes the gap.
static SPAWN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Take the spawn lock; hold the guard only around `Command::spawn`.
pub fn spawn_lock() -> std::sync::MutexGuard<'static, ()> {
    SPAWN_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
