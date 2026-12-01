//! Starting codex and making sure every process it starts goes away.
//!
//! - Unix: the child leads a new process group; stopping sends `SIGTERM` to
//!   the group, then `SIGKILL` after 3 s (codex.js:229-234 sent only `SIGTERM`).
//! - Windows: the child runs without a console window (`CREATE_NO_WINDOW`) inside
//!   a Job Object with `KILL_ON_JOB_CLOSE`, so closing the job ends the whole
//!   tree. The child starts suspended and only runs once it is in the job, so
//!   nothing it starts can escape; if no job can be had, stopping falls back
//!   to `taskkill /T /F`. A `.cmd`/`.bat` shim (npm's `codex.cmd`) is started through
//!   `cmd.exe /d /v:off /s /c` with every argument quoted and escaped
//!   ([`cmd_command_line`]); the prompt never goes on the command line.
//!
//! [`ProcessTree`] stops the tree when it is dropped, so a cancelled or
//! dropped request never leaves codex running.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::ExitStatus;
#[cfg(unix)]
use std::time::Duration;
use tokio::process::Child;

/// Grace period between the polite and the forced stop.
#[cfg(unix)]
const KILL_GRACE: Duration = Duration::from_secs(3);

/// Build the command that runs `bin args…` (through `cmd.exe` for a Windows
/// batch shim). Errors only when an argument cannot be passed to `cmd.exe` safely.
pub(crate) fn command(bin: &Path, args: &[OsString]) -> Result<tokio::process::Command, String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let is_batch = bin
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
        let mut command = if is_batch {
            let mut command = std::process::Command::new(cmd_exe());
            command.raw_arg(cmd_command_line(bin, args)?);
            command
        } else {
            let mut command = std::process::Command::new(bin);
            command.args(args);
            command
        };
        command.creation_flags(BASE_CREATION_FLAGS);
        let mut command = tokio::process::Command::from(command);
        command.kill_on_drop(true);
        Ok(command)
    }
    #[cfg(not(windows))]
    {
        let mut command = std::process::Command::new(bin);
        command.args(args);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut command = tokio::process::Command::from(command);
        command.kill_on_drop(true);
        Ok(command)
    }
}

/// The creation flags [`command`] sets; [`ProcessTree::spawn`] adds `CREATE_SUSPENDED`.
#[cfg(windows)]
const BASE_CREATION_FLAGS: u32 = windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

/// `%SystemRoot%\System32\cmd.exe` (not `%ComSpec%`, which any parent may point elsewhere).
#[cfg(windows)]
fn cmd_exe() -> std::path::PathBuf {
    system32("cmd.exe")
}

/// A program in `%SystemRoot%\System32`.
#[cfg(windows)]
fn system32(program: &str) -> std::path::PathBuf {
    let root = std::env::var_os("SystemRoot").filter(|root| !root.is_empty()).unwrap_or_else(|| OsString::from(r"C:\Windows"));
    std::path::PathBuf::from(root).join("System32").join(program)
}

/// Fallback tree kill when the child is not in a job: `taskkill /T /F /PID pid`,
/// without a console window. Must run while the child is still alive (taskkill
/// finds the tree from it). Returns the taskkill process, if it started.
#[cfg(windows)]
fn taskkill_tree(pid: u32) -> Option<std::process::Child> {
    use std::os::windows::process::CommandExt;
    let mut command = std::process::Command::new(system32("taskkill.exe"));
    command
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(BASE_CREATION_FLAGS);
    let _guard = spawn_lock();
    match command.spawn() {
        Ok(child) => Some(child),
        Err(error) => {
            tracing::warn!("codex: could not start taskkill for pid {pid}: {error}");
            None
        }
    }
}

/// The text after `cmd.exe` for running a batch file: `/d /v:off /s /c ""bin" "arg"…"`.
///
/// `/d` skips AutoRun commands, `/v:off` turns off `!var!` expansion and `/s`
/// makes cmd strip exactly the outer quotes. Every argument is quoted, so
/// `& | < > ^ ( )` stay literal; quotes are doubled (cmd stays inside the
/// quoted string, the CRT reads `""` as one quote); backslashes before a quote
/// are doubled; `%` is broken up with an empty `%cd:~,%` substring so no
/// `%VAR%` expands (the same scheme as Rust's own batch-file quoting, the fix
/// for CVE-2024-24576). Line breaks and NUL cannot be passed and are refused.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn cmd_command_line(bin: &Path, args: &[OsString]) -> Result<String, String> {
    let mut line = String::from("/d /v:off /s /c \"");
    let bin = bin.to_str().ok_or("the codex path is not valid Unicode")?;
    append_cmd_arg(&mut line, bin)?;
    for arg in args {
        line.push(' ');
        append_cmd_arg(&mut line, arg.to_str().ok_or("an argument is not valid Unicode")?)?;
    }
    line.push('"');
    Ok(line)
}

fn append_cmd_arg(line: &mut String, arg: &str) -> Result<(), String> {
    if arg.contains(['\r', '\n', '\0']) {
        return Err("an argument contains a line break or NUL, which cmd.exe cannot pass on".into());
    }
    line.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => {
                backslashes += 1;
                line.push(c);
                continue;
            }
            '"' => {
                push_backslashes(line, backslashes);
                line.push_str("\"\"");
            }
            '%' => line.push_str("%%cd:~,%"),
            _ => line.push(c),
        }
        backslashes = 0;
    }
    push_backslashes(line, backslashes);
    line.push('"');
    Ok(())
}

/// Repeat the backslashes that precede a quote, so the CRT reads them literally.
fn push_backslashes(line: &mut String, count: usize) {
    for _ in 0..count {
        line.push('\\');
    }
}

pub(crate) use studio_core::process::spawn_lock;

/// A running codex process and everything it started. Dropping it before the
/// process exited stops the whole tree.
pub(crate) struct ProcessTree {
    child: Option<Child>,
    /// The process group (Unix): the child's pid.
    #[cfg(unix)]
    pgid: Option<i32>,
    #[cfg(windows)]
    job: Option<job::Job>,
    /// The child's pid (Windows), for the `taskkill` fallback when there is no job.
    #[cfg(windows)]
    pid: Option<u32>,
    /// Set once the child has been waited for after exiting on its own.
    exited: bool,
}

impl ProcessTree {
    /// Spawn `command` (built by [`command`]) and take charge of its tree.
    pub(crate) fn spawn(command: &mut tokio::process::Command) -> io::Result<Self> {
        #[cfg(windows)]
        {
            Self::spawn_in_job(command)
        }
        #[cfg(not(windows))]
        {
            let child = {
                let _guard = spawn_lock();
                command.spawn()?
            };
            #[cfg(unix)]
            {
                let pgid = child.id().and_then(|pid| i32::try_from(pid).ok());
                Ok(Self { child: Some(child), pgid, exited: false })
            }
            #[cfg(not(unix))]
            {
                Ok(Self { child: Some(child), exited: false })
            }
        }
    }

    /// Windows: start the child suspended, put it in a fresh job, then let it
    /// run. Nothing it starts can leave the job, so the whole tree dies with it.
    /// Without a job (creating or assigning it failed) the child still runs, and
    /// stopping falls back to `taskkill /T /F`.
    #[cfg(windows)]
    fn spawn_in_job(command: &mut tokio::process::Command) -> io::Result<Self> {
        use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
        let job = job::Job::new().map_err(|error| tracing::warn!("codex: could not create a job object: {error}")).ok();
        let suspended = job.is_some();
        command.creation_flags(BASE_CREATION_FLAGS | if suspended { CREATE_SUSPENDED } else { 0 });
        let child = {
            let _guard = spawn_lock();
            command.spawn()
        };
        command.creation_flags(BASE_CREATION_FLAGS);
        let child = child?;
        let pid = child.id();
        let job = job.and_then(|job| {
            let handle = child.raw_handle().ok_or_else(|| io::Error::other("the process handle is gone"));
            match handle.and_then(|handle| job.assign(handle)) {
                Ok(()) => Some(job),
                Err(error) => {
                    tracing::warn!("codex: could not put the process in a job object: {error}");
                    None
                }
            }
        });
        let mut tree = Self { child: Some(child), job, pid, exited: false };
        if suspended {
            let resumed = pid.ok_or_else(|| io::Error::other("the process has no pid")).and_then(job::resume_process);
            if let Err(error) = resumed {
                // The child never ran, so it started nothing: killing it is enough.
                tracing::warn!("codex: could not resume the process: {error}");
                if let Some(mut child) = tree.child.take() {
                    if let Some(job) = tree.job.take() {
                        job.terminate();
                    }
                    let _ = child.start_kill();
                }
                return Err(io::Error::other(format!("could not start the process: {error}")));
            }
        }
        Ok(tree)
    }

    /// The child (its pipes are taken by the caller).
    pub(crate) fn child_mut(&mut self) -> io::Result<&mut Child> {
        self.child.as_mut().ok_or_else(|| io::Error::other("codex process is gone"))
    }

    /// The child's pid while it runs.
    pub(crate) fn id(&self) -> Option<u32> {
        self.child.as_ref().and_then(Child::id)
    }

    /// Wait for the child to exit on its own.
    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child_mut()?.wait().await;
        if status.is_ok() {
            self.exited = true;
        }
        status
    }

    /// Stop the whole tree and wait for the child: `SIGTERM` to the group,
    /// `SIGKILL` after 3 s (Unix); terminate the job (Windows).
    pub(crate) async fn shutdown(&mut self) -> Option<ExitStatus> {
        let mut child = self.child.take()?;
        #[cfg(unix)]
        {
            let pgid = self.pgid;
            if !self.exited {
                signal_group(pgid, libc::SIGTERM);
            }
            let status = match tokio::time::timeout(KILL_GRACE, child.wait()).await {
                Ok(status) => {
                    // The leader is gone; kill whatever of its group ignored SIGTERM.
                    if group_alive(pgid) {
                        signal_group(pgid, libc::SIGKILL);
                    }
                    status.ok()
                }
                Err(_) => {
                    signal_group(pgid, libc::SIGKILL);
                    child.wait().await.ok()
                }
            };
            self.exited = true;
            status
        }
        #[cfg(windows)]
        {
            if let Some(job) = self.job.take() {
                job.terminate();
            } else if let (false, Some(pid)) = (self.exited, self.pid) {
                // No job: end the tree before the child, while taskkill can still find it.
                if let Some(mut taskkill) = taskkill_tree(pid) {
                    let _ = tokio::task::spawn_blocking(move || taskkill.wait()).await;
                }
            }
            let _ = child.start_kill();
            let status = child.wait().await.ok();
            self.exited = true;
            status
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = child.start_kill();
            let status = child.wait().await.ok();
            self.exited = true;
            status
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let Some(mut child) = self.child.take() else { return };
            let pgid = self.pgid;
            if self.exited {
                // codex is gone, but a grandchild may still hold its pipes
                // (the run was dropped while draining them): end the group.
                if group_alive(pgid) {
                    signal_group(pgid, libc::SIGKILL);
                }
                return;
            }
            signal_group(pgid, libc::SIGTERM);
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => {
                    runtime.spawn(async move {
                        match tokio::time::timeout(KILL_GRACE, child.wait()).await {
                            Ok(_) => {
                                if group_alive(pgid) {
                                    signal_group(pgid, libc::SIGKILL);
                                }
                            }
                            Err(_) => {
                                signal_group(pgid, libc::SIGKILL);
                                let _ = child.wait().await;
                            }
                        }
                    });
                }
                Err(_) => {
                    signal_group(pgid, libc::SIGKILL);
                    let _ = child.start_kill();
                }
            }
        }
        #[cfg(windows)]
        {
            // Closing the job (its Drop) kills every process still in it.
            if let Some(job) = self.job.take() {
                if !self.exited {
                    job.terminate();
                }
            } else if let (false, Some(pid), true) = (self.exited, self.pid, self.child.is_some()) {
                // No job: end the tree with taskkill. The child (which taskkill
                // walks the tree from, and also kills) is dropped, and so killed,
                // only once taskkill is done; a thread waits so Drop never blocks.
                if let Some(mut taskkill) = taskkill_tree(pid) {
                    let child = self.child.take();
                    std::thread::spawn(move || {
                        let _ = taskkill.wait();
                        drop(child);
                    });
                    return;
                }
            }
            if let Some(mut child) = self.child.take() {
                if !self.exited {
                    let _ = child.start_kill();
                }
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            if let Some(mut child) = self.child.take() {
                if !self.exited {
                    let _ = child.start_kill();
                }
            }
        }
    }
}

#[cfg(unix)]
fn signal_group(pgid: Option<i32>, signal: libc::c_int) {
    if let Some(pgid) = pgid.filter(|pgid| *pgid > 1) {
        // SAFETY: plain syscall on a process group this module created.
        unsafe { libc::killpg(pgid, signal) };
    }
}

/// True while any process is left in the group. Checked before a late
/// `SIGKILL` so a group id is only signalled while it is still reserved.
#[cfg(unix)]
fn group_alive(pgid: Option<i32>) -> bool {
    // SAFETY: signal 0 only checks for existence and permission.
    pgid.filter(|pgid| *pgid > 1).is_some_and(|pgid| unsafe { libc::killpg(pgid, 0) } == 0)
}

#[cfg(windows)]
mod job {
    use std::io;
    use std::os::windows::io::RawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32};
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    /// An anonymous Job Object that kills its processes when its last handle closes.
    pub(crate) struct Job(HANDLE);

    // SAFETY: a job handle is a kernel handle usable from any thread.
    unsafe impl Send for Job {}
    // SAFETY: as above; the methods only pass the handle to thread-safe Win32 calls.
    unsafe impl Sync for Job {}

    impl Job {
        pub(crate) fn new() -> io::Result<Self> {
            // SAFETY: null attributes and name create an unnamed job with default security.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self(handle);
            // SAFETY: an all-zero JOBOBJECT_EXTENDED_LIMIT_INFORMATION is a valid "no limits" value.
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `info` lives across the call and the size matches its type.
            let ok = unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    std::ptr::addr_of!(info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }

        pub(crate) fn assign(&self, process: RawHandle) -> io::Result<()> {
            // SAFETY: both handles are valid: the job is ours, the process handle belongs to a live tokio Child.
            if unsafe { AssignProcessToJobObject(self.0, process as HANDLE) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub(crate) fn terminate(&self) {
            // SAFETY: the job handle is valid until Drop.
            unsafe { TerminateJobObject(self.0, 1) };
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: closing our own handle once; KILL_ON_JOB_CLOSE ends any process left in it.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Resume every thread of a process started with `CREATE_SUSPENDED` (only
    /// its main thread exists then). The caller holds the process handle, so
    /// `pid` cannot be reused meanwhile. Errors when no thread was resumed.
    pub(crate) fn resume_process(pid: u32) -> io::Result<()> {
        // SAFETY: a thread snapshot needs no process handle; the result is checked below.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
            return Err(io::Error::last_os_error());
        }
        let snapshot = Owned(snapshot);
        // SAFETY: an all-zero THREADENTRY32 is valid once dwSize is set.
        let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut resumed = 0usize;
        let mut last_error = None;
        // SAFETY: the snapshot handle is valid and `entry` is a correctly sized THREADENTRY32.
        let mut more = unsafe { Thread32First(snapshot.0, &mut entry) } != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: plain open by thread id; the result is checked.
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                if thread.is_null() {
                    last_error = Some(io::Error::last_os_error());
                } else {
                    let thread = Owned(thread);
                    // SAFETY: a valid thread handle opened with THREAD_SUSPEND_RESUME.
                    if unsafe { ResumeThread(thread.0) } == u32::MAX {
                        last_error = Some(io::Error::last_os_error());
                    } else {
                        resumed += 1;
                    }
                }
            }
            // SAFETY: as for Thread32First.
            more = unsafe { Thread32Next(snapshot.0, &mut entry) } != 0;
        }
        if resumed > 0 {
            Ok(())
        } else {
            Err(last_error.unwrap_or_else(|| io::Error::other(format!("no thread found for pid {pid}"))))
        }
    }

    /// A kernel handle closed on drop.
    struct Owned(HANDLE);

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: a handle this module opened, closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(bin: &str, args: &[&str]) -> Result<String, String> {
        cmd_command_line(Path::new(bin), &args.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn cmd_line_quotes_every_argument() {
        assert_eq!(
            line(r"C:\Users\A B\AppData\Roaming\npm\codex.cmd", &["exec", "-c", r#"model_reasoning_effort="low""#, "-"]).unwrap(),
            r#"/d /v:off /s /c ""C:\Users\A B\AppData\Roaming\npm\codex.cmd" "exec" "-c" "model_reasoning_effort=""low""" "-"""#
        );
    }

    #[test]
    fn cmd_line_neutralises_metacharacters() {
        // Everything stays inside quotes: & | < > ^ are literal there.
        assert_eq!(line("c.cmd", &["a & calc | x > y ^"]).unwrap(), r#"/d /v:off /s /c ""c.cmd" "a & calc | x > y ^"""#);
        // A quote cannot end the quoted string early.
        assert_eq!(line("c.cmd", &[r#"x" & calc & ""#]).unwrap(), r#"/d /v:off /s /c ""c.cmd" "x"" & calc & """""#);
        // %VAR% does not expand.
        assert_eq!(line("c.cmd", &["%PATH%"]).unwrap(), r#"/d /v:off /s /c ""c.cmd" "%%cd:~,%PATH%%cd:~,%"""#);
        // Backslashes before a quote or the closing quote are doubled.
        assert_eq!(line("c.cmd", &[r"C:\dir\", r#"a\"b"#]).unwrap(), r#"/d /v:off /s /c ""c.cmd" "C:\dir\\" "a\\""b"""#);
        assert!(line("c.cmd", &["two\nlines"]).is_err());
        assert!(line("c.cmd", &["nul\0"]).is_err());
    }

    /// The child starts suspended and must be resumed once it is in the job,
    /// or it would never exit.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_child_runs_after_joining_its_job() {
        let mut command = command(&cmd_exe(), &[OsString::from("/d"), OsString::from("/c"), OsString::from("exit 7")]).unwrap();
        command.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        let mut tree = ProcessTree::spawn(&mut command).unwrap();
        assert!(tree.job.is_some(), "the child should be in a job");
        let status = tokio::time::timeout(std::time::Duration::from_secs(20), tree.wait()).await.expect("the suspended child was never resumed").unwrap();
        assert_eq!(status.code(), Some(7));
    }

    /// The child is in the job before it runs, so it and its children die with it.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_child_is_in_its_job_and_shutdown_ends_it() {
        use windows_sys::Win32::System::JobObjects::IsProcessInJob;
        let args = ["/d", "/c", "ping -n 60 127.0.0.1 >nul"].map(OsString::from);
        let mut command = command(&cmd_exe(), &args).unwrap();
        command.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        let mut tree = ProcessTree::spawn(&mut command).unwrap();
        let handle = tree.child_mut().unwrap().raw_handle().unwrap();
        let mut in_job = 0;
        // SAFETY: the process handle is live while `tree` holds the child; a null job means "any job".
        assert_ne!(unsafe { IsProcessInJob(handle as _, std::ptr::null_mut(), &mut in_job) }, 0);
        assert_ne!(in_job, 0, "the child should be in a job");
        let status = tokio::time::timeout(std::time::Duration::from_secs(20), tree.shutdown()).await.expect("shutdown hung");
        assert!(status.is_some_and(|status| !status.success()));
    }
}
