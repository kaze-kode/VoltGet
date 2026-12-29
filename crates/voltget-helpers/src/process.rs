// SPDX-License-Identifier: AGPL-3.0-only
//! Running a helper: confined, bounded, cancellable, and leaving nothing behind.
//!
//! * The executable is an already-verified absolute path; arguments are an
//!   array handed to the OS as-is. There is no shell anywhere.
//! * The environment is cleared down to what Windows programs need to start
//!   (`SystemRoot`, a private `TEMP`), so no `PATH` lookup and no inherited
//!   configuration or credentials reach the helper.
//! * stdout and stderr are read concurrently with hard caps; a helper that
//!   floods output is stopped, not buffered. [`run_streaming`] also hands
//!   each chunk on as it arrives, for a helper that reports progress while
//!   it works rather than only at the end.
//! * The process is placed in a job object that kills every process in it
//!   when the job handle closes. yt-dlp's standalone executable is a
//!   bootloader that starts a second process; killing only the first would
//!   orphan the second. Cancellation, timeout, output overflow and drop all
//!   end the whole tree, and `run` returns only after it has exited.
//!
//! On Linux the same guarantees are kept by other means (`docs/MEDIA-HELPERS.md`,
//! Linux):
//!
//! * The helper leads its own process group (`setpgid`), and the group is
//!   what is ended (`kill(-group, SIGKILL)`) on cancellation, timeout,
//!   overflow and drop. `PR_SET_PDEATHSIG` ends the helper if VoltGet itself
//!   dies without cleaning up.
//! * The environment is `TEMP`/`TMP`/`TMPDIR` and `HOME` (all the private
//!   folder), `LANG=C.UTF-8`, and for an approved helper a `PATH` that names
//!   nothing.
//! * An approved helper is opened without following links, hashed through
//!   that descriptor, and the descriptor itself is run (`/proc/self/fd/N`),
//!   so what runs is what was hashed even though Linux cannot lock the file.
//! * Below-normal priority is `nice` 10; the memory limit is `RLIMIT_DATA`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};


#[derive(Clone)]
pub struct RunOptions {
    pub timeout: Duration,
    pub cancel: Arc<AtomicBool>,
    /// Largest stdout kept. yt-dlp's JSON for one video is well under this.
    pub max_stdout: usize,
    /// stderr is kept only as a tail for diagnostics.
    pub max_stderr: usize,
    /// Private temporary directory for the helper (`TEMP`/`TMP`).
    pub temp_dir: PathBuf,
    /// Extra environment variables, by name. Only this account can read them
    /// while the helper runs (arguments, every account): the policy proxy's
    /// address, with its password, goes here. Values are never printed.
    pub env: Vec<(String, String)>,
    /// Bytes written to the helper's stdin, which is then closed. For a
    /// secret the helper would otherwise take as an argument, where every
    /// process on the machine can read it. `None`: stdin is empty.
    pub stdin: Option<StdinSecret>,
    /// The helper's CPU priority. Media work runs below normal so a long
    /// encode never makes the desktop or the downloads themselves sluggish.
    pub priority: Priority,
    /// Most memory the helper and everything it starts may commit together
    /// (a job object limit). On Linux, the most each of its processes may
    /// have in private writable memory (`RLIMIT_DATA`, the nearest to a
    /// commit limit; see `docs/MEDIA-HELPERS.md`). `None`: no limit.
    pub memory_limit: Option<u64>,
}

impl std::fmt::Debug for RunOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env: Vec<&str> = self.env.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("RunOptions").field("timeout", &self.timeout).field("temp_dir", &self.temp_dir).field("env", &env).finish_non_exhaustive()
    }
}

/// A helper's CPU priority class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Priority {
    #[default]
    Normal,
    BelowNormal,
}

/// What a helper reads on its stdin. Never printed, and wiped when dropped.
#[derive(Clone)]
pub struct StdinSecret(Vec<u8>);

impl StdinSecret {
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }
}

impl std::fmt::Debug for StdinSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StdinSecret(<redacted>)")
    }
}

impl Drop for StdinSecret {
    fn drop(&mut self) {
        // Overwrite before the allocation is freed, so the secret does not
        // linger in memory that is handed out again. The fence keeps the
        // writes from being optimised away as dead.
        for b in self.0.iter_mut() {
            // SAFETY: `b` is a valid, aligned, exclusive reference.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        std::sync::atomic::compiler_fence(Ordering::SeqCst);
    }
}

impl RunOptions {
    pub fn new(temp_dir: PathBuf, timeout: Duration, cancel: Arc<AtomicBool>) -> Self {
        Self {
            timeout,
            cancel,
            max_stdout: 32 * 1024 * 1024,
            max_stderr: 64 * 1024,
            temp_dir,
            env: Vec::new(),
            stdin: None,
            priority: Priority::Normal,
            memory_limit: None,
        }
    }
}

#[derive(Debug)]
pub struct RunOutput {
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    /// Last bytes of stderr, lossily decoded.
    pub stderr_tail: String,
    pub elapsed: Duration,
}

impl RunOutput {
    pub fn success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("could not start the helper: {0}")]
    Spawn(std::io::Error),
    #[error("the helper was cancelled")]
    Cancelled,
    #[error("the helper did not finish within {0:?}")]
    TimedOut(Duration),
    #[error("the helper wrote more output than allowed")]
    OutputTooLarge,
    #[error("helper I/O failed: {0}")]
    Io(std::io::Error),
    /// The file is no longer the build that was approved: it was replaced or
    /// changed after it was checked. It was not run.
    #[error("the helper changed after it was checked, so it was not run")]
    Changed,
}

/// Run a verified helper. Its file is opened first with no sharing for
/// writing or deleting, so nothing can replace or change it until the
/// process has ended; hashed again through that handle; and run only if it
/// is still the approved build. This closes the gap between checking a
/// helper and starting it.
pub async fn run_binary(bin: &crate::HelperBinary, args: &[OsString], opts: &RunOptions) -> Result<RunOutput, RunError> {
    run_binary_streaming(bin, args, opts, &|_| {}).await
}

/// [`run_binary`], handing each chunk of stdout on as [`run_streaming`] does.
pub async fn run_binary_streaming(
    bin: &crate::HelperBinary,
    args: &[OsString],
    opts: &RunOptions,
    on_stdout: &(dyn Fn(&[u8]) + Send + Sync),
) -> Result<RunOutput, RunError> {
    // The executable and every companion file (DLLs it loads from its
    // folder): locked against change, hashed through the lock, compared.
    let mut files = vec![(bin.path.clone(), bin.sha256.clone())];
    files.extend(bin.companions.iter().cloned());
    let (exe, companions) = (bin.path.clone(), bin.companions.clone());
    let locks = tokio::task::spawn_blocking(move || -> std::io::Result<Result<Vec<std::fs::File>, ()>> {
        let mut held = Vec::with_capacity(files.len());
        for (path, want) in &files {
            let (lock, got) = lock_and_hash(path)?;
            if !got.eq_ignore_ascii_case(want) {
                return Ok(Err(()));
            }
            held.push(lock);
        }
        // An unpacked build's folder: nothing in it that was not approved.
        if !crate::resolve::nothing_unexpected(&exe, &companions)? {
            return Ok(Err(()));
        }
        Ok(Ok(held))
    })
    .await
    .map_err(|e| RunError::Io(std::io::Error::other(e.to_string())))?
    .map_err(RunError::Io)?
    .map_err(|()| RunError::Changed)?;
    // Linux cannot hold a file unchangeable as Windows does. What starts
    // there is the descriptor just hashed, never the name looked up again;
    // without /proc to run it through, nothing is run.
    #[cfg(target_os = "linux")]
    let program = linux::descriptor_path(&locks[0]).map_err(RunError::Spawn)?;
    #[cfg(not(target_os = "linux"))]
    let program = bin.path.clone();
    let out = run_inner(&program, Some(bin.path.as_os_str()), true, args, opts, on_stdout).await;
    drop(locks);
    out
}

/// Open `path` so it cannot be written, renamed or deleted while the handle
/// lives, and hash it through that handle. On Linux, where no open can
/// prevent that, the file is opened without following a symbolic link and
/// must be a regular file; the caller then runs this very descriptor.
fn lock_and_hash(path: &Path) -> std::io::Result<(std::fs::File, String)> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x1;
        options.share_mode(FILE_SHARE_READ);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Not through a link, and never waiting on a FIFO put in its place.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    #[cfg(target_os = "linux")]
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the helper is not a regular file"));
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok((file, hex::encode(hasher.finalize())))
}

/// Run `exe` and wait for it, buffering its stdout.
pub async fn run(exe: &Path, args: &[OsString], opts: &RunOptions) -> Result<RunOutput, RunError> {
    run_streaming(exe, args, opts, &|_| {}).await
}

/// [`run`], handing each chunk of stdout to `on_stdout` as it arrives.
///
/// The chunk boundaries are the pipe's, not the helper's: a caller that
/// wants lines or tokens reassembles them itself. The output is still capped
/// the same way, so a helper that floods is still stopped.
pub async fn run_streaming(
    exe: &Path,
    args: &[OsString],
    opts: &RunOptions,
    on_stdout: &(dyn Fn(&[u8]) + Send + Sync),
) -> Result<RunOutput, RunError> {
    run_inner(exe, None, false, args, opts, on_stdout).await
}

/// Start `program` and see it through. `arg0` is the name the helper is
/// given for itself (on Linux, where `program` is the descriptor's
/// `/proc/self/fd/N`); `approved`: an approved helper, which also gets a
/// `PATH` that names nothing on Linux. Other programs run through
/// [`run`] (7-Zip, a virus scanner the user chose) keep theirs unset.
async fn run_inner(
    program: &Path,
    arg0: Option<&std::ffi::OsStr>,
    approved: bool,
    args: &[OsString],
    opts: &RunOptions,
    on_stdout: &(dyn Fn(&[u8]) + Send + Sync),
) -> Result<RunOutput, RunError> {
    #[cfg(not(target_os = "linux"))]
    let _ = (arg0, approved);
    std::fs::create_dir_all(&opts.temp_dir).map_err(RunError::Spawn)?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .env_clear()
        .env("TEMP", &opts.temp_dir)
        .env("TMP", &opts.temp_dir)
        .current_dir(&opts.temp_dir)
        .stdin(if opts.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(root) = std::env::var_os("SystemRoot") {
        cmd.env("SystemRoot", root);
    }
    #[cfg(target_os = "linux")]
    {
        // Without these a Linux program falls back to the user's own:
        // TMPDIR is where yt-dlp_linux (PyInstaller) unpacks its Python;
        // HOME as the private folder keeps the user's ~/.config, ~/.cache,
        // ~/.netrc and fontconfig cache out of reach (Python and fontconfig
        // read the account's home from the password file when HOME is
        // unset); LANG makes text and file names UTF-8.
        cmd.env("TMPDIR", &opts.temp_dir).env("HOME", &opts.temp_dir).env("LANG", "C.UTF-8");
        if approved {
            // With no PATH, Python and the C library search /bin:/usr/bin,
            // so yt-dlp would find and run a system ffmpeg it probes for.
            // A PATH that names nothing keeps "approved programs only, by
            // full path"; no helper needs one (yt-dlp is given QuickJS by
            // its full path, PyInstaller restarts itself by its full path).
            cmd.env("PATH", linux::NO_PATH);
        }
        if let Some(name) = arg0 {
            cmd.arg0(name);
        }
        linux::confine(&mut cmd, opts.priority, opts.memory_limit);
    }
    for (k, v) in &opts.env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        // No console window flashes up for a background helper.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        let priority = match opts.priority {
            Priority::Normal => 0,
            Priority::BelowNormal => BELOW_NORMAL_PRIORITY_CLASS,
        };
        cmd.creation_flags(CREATE_NO_WINDOW | priority);
    }

    let started = Instant::now();
    let mut child = cmd.spawn().map_err(RunError::Spawn)?;
    let job = job::Job::contain_limited(&child, opts.memory_limit);

    // A few bytes at most: they fit the pipe's buffer, so this never waits
    // on the helper reading them. A helper that exits without reading is
    // not an error; closing stdin afterwards is what tells it there is no
    // more.
    if let (Some(input), Some(mut pipe)) = (&opts.stdin, child.stdin.take()) {
        let _ = pipe.write_all(&input.0).await;
        let _ = pipe.shutdown().await;
        drop(pipe);
    }

    let mut stdout = child.stdout.take().expect("stdout piped");
    let mut stderr = child.stderr.take().expect("stderr piped");
    let max_out = opts.max_stdout;
    let max_err = opts.max_stderr;

    let read_out = async {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = stdout.read(&mut chunk).await.map_err(RunError::Io)?;
            if n == 0 {
                return Ok(buf);
            }
            on_stdout(&chunk[..n]);
            if buf.len() + n > max_out {
                return Err(RunError::OutputTooLarge);
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    };
    let read_err = async move {
        let mut tail: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match stderr.read(&mut chunk).await {
                Ok(0) | Err(_) => return Ok::<_, RunError>(tail),
                Ok(n) => {
                    tail.extend_from_slice(&chunk[..n]);
                    if tail.len() > max_err {
                        let cut = tail.len() - max_err;
                        tail.drain(..cut);
                    }
                }
            }
        }
    };
    let cancel = opts.cancel.clone();
    let watch_cancel = async move {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    let work = async {
        // `try_join!`, not `join!`: a stdout that overflows must end the run
        // now. Waiting for stderr as well waited for a helper blocked writing
        // the stdout nobody read any more, so the overflow was only ever
        // stopped by the timeout (24 hours for a recording).
        let (out, err) = tokio::try_join!(read_out, read_err)?;
        let status = child.wait().await.map_err(RunError::Io)?;
        Ok::<_, RunError>((out, err, status))
    };

    let outcome = tokio::select! {
        r = work => r,
        _ = watch_cancel => Err(RunError::Cancelled),
        _ = tokio::time::sleep(opts.timeout) => Err(RunError::TimedOut(opts.timeout)),
    };

    // A cancel asked for while the helper ran is a cancelled run, even when
    // the helper ended by itself before the watcher's next look (it looks
    // every 100 ms, and a short job can end between two looks). Without
    // this, which of the two won was the machine's timing: the caller that
    // asked to stop was sometimes told the work had been done.
    let outcome = match outcome {
        Ok(_) if opts.cancel.load(Ordering::Relaxed) => Err(RunError::Cancelled),
        other => other,
    };

    match outcome {
        Ok((stdout, stderr, status)) => Ok(RunOutput {
            exit_code: status.code(),
            stdout,
            stderr_tail: String::from_utf8_lossy(&stderr).into_owned(),
            elapsed: started.elapsed(),
        }),
        Err(e) => {
            // End the whole tree, then wait for the direct child so it is
            // reaped before we report.
            job.terminate();
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
            Err(e)
        }
    }
}

/// Job objects: a process and everything it starts, ended together. Also
/// used for the Core's provider programs.
#[cfg(windows)]
pub mod job {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    /// A job object holding one helper and everything it starts. Closing the
    /// handle (on drop) kills them all.
    pub struct Job(HANDLE);

    // The handle is only used for kill/close, which are thread-safe.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub fn contain(child: &tokio::process::Child) -> Self {
            Self::contain_limited(child, None)
        }

        /// As [`Job::contain`], and the job may commit at most `memory`
        /// bytes: an allocation beyond it fails in the helper.
        pub fn contain_limited(child: &tokio::process::Child, memory: Option<u64>) -> Self {
            // SAFETY: plain Win32 calls with owned handles; failures leave a
            // null job, and kill_on_drop still ends the direct child.
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return Job(std::ptr::null_mut());
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if let Some(bytes) = memory {
                    info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
                    info.JobMemoryLimit = usize::try_from(bytes).unwrap_or(usize::MAX);
                }
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if let Some(h) = child.raw_handle() {
                    AssignProcessToJobObject(job, h as HANDLE);
                }
                Job(job)
            }
        }

        pub fn terminate(&self) {
            if !self.0.is_null() {
                // SAFETY: valid job handle owned by self.
                unsafe {
                    TerminateJobObject(self.0, 1);
                }
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: closing our own handle; KILL_ON_JOB_CLOSE ends any
                // process still in the job.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }
}

/// On Linux: the process group a helper leads (`run_streaming` starts each
/// in its own), ended as one with SIGKILL by `terminate` and on drop, as
/// closing a job object ends a Windows job. A child that does not lead a
/// group of its own (a provider program) is left to `kill_on_drop`, as
/// before.
#[cfg(target_os = "linux")]
pub mod job {
    pub struct Job(Option<libc::pid_t>);

    impl Job {
        pub fn contain(child: &tokio::process::Child) -> Self {
            Self::contain_limited(child, None)
        }

        /// The memory limit itself is set as the helper starts
        /// (`RLIMIT_DATA`, see `RunOptions::memory_limit`).
        pub fn contain_limited(child: &tokio::process::Child, _memory: Option<u64>) -> Self {
            let Some(pid) = child.id().and_then(|p| libc::pid_t::try_from(p).ok()) else {
                return Job(None);
            };
            // SAFETY: getpgid only reads the process table.
            let leads = unsafe { libc::getpgid(pid) } == pid;
            Job(leads.then_some(pid))
        }

        pub fn terminate(&self) {
            if let Some(group) = self.0 {
                // SAFETY: a signal to the helper's own group. Its id cannot
                // be handed to another process while the leader (even
                // exited, until it is reaped) or any member exists.
                unsafe {
                    libc::kill(-group, libc::SIGKILL);
                }
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            self.terminate();
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub mod job {
    pub struct Job;
    impl Job {
        pub fn contain(_child: &tokio::process::Child) -> Self {
            Job
        }
        pub fn contain_limited(_child: &tokio::process::Child, _memory: Option<u64>) -> Self {
            Job
        }
        pub fn terminate(&self) {}
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::AsRawFd;
    use std::path::PathBuf;

    use super::Priority;

    /// The `PATH` an approved helper gets: a folder that does not exist.
    pub(super) const NO_PATH: &str = "/nonexistent";

    /// How much lower a below-normal helper runs than VoltGet (`nice` adds).
    pub(super) const BELOW_NORMAL_NICE: libc::c_int = 10;

    /// `/proc/self/fd/N` for `file`. Starting it runs the file this
    /// descriptor holds (the kernel opens what the descriptor refers to,
    /// even if the name now points elsewhere or nowhere), as `fexecve`
    /// does; the descriptor is close-on-exec, which an ELF program does not
    /// need after the start. Refused when /proc is not mounted or does not
    /// show this very file.
    pub(super) fn descriptor_path(file: &std::fs::File) -> std::io::Result<PathBuf> {
        let path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        let held = file.metadata()?;
        match std::fs::metadata(&path) {
            Ok(m) if m.dev() == held.dev() && m.ino() == held.ino() => Ok(path),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "/proc is not available, so the checked helper cannot be run from what was checked; it was not run",
            )),
        }
    }

    /// Set in the child between fork and exec: its own process group, ended
    /// with VoltGet, the priority and the memory limit asked for.
    pub(super) fn confine(cmd: &mut tokio::process::Command, priority: Priority, memory: Option<u64>) {
        let parent = std::process::id() as libc::pid_t;
        let lower = priority == Priority::BelowNormal;
        // SAFETY: the closure makes only async-signal-safe system calls
        // (setpgid, prctl, getppid, nice, getrlimit, setrlimit) on values
        // copied into it, and allocates nothing.
        unsafe {
            cmd.pre_exec(move || {
                // Its own group: the helper and all it starts end together.
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // Ended if VoltGet dies without ending it.
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // VoltGet died before that took hold: do not start at all.
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                if lower {
                    // Failing to lower it is not a reason not to run.
                    let _ = libc::nice(BELOW_NORMAL_NICE);
                }
                if let Some(bytes) = memory {
                    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
                    if libc::getrlimit(libc::RLIMIT_DATA, &mut limit) == 0 {
                        let cap = (bytes as libc::rlim_t).min(limit.rlim_max);
                        limit.rlim_cur = cap;
                        limit.rlim_max = cap;
                        // As on Windows, a limit that cannot be set leaves none.
                        let _ = libc::setrlimit(libc::RLIMIT_DATA, &limit);
                    }
                }
                Ok(())
            });
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// A copy of a small Windows program, as a stand-in helper.
    fn stand_in(tag: &str) -> PathBuf {
        let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let dir = std::env::temp_dir().join(format!("voltget-helper-lock-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("stand-in.exe");
        std::fs::copy(root.join("System32").join("where.exe"), &exe).unwrap();
        exe
    }

    fn binary(path: &Path) -> crate::HelperBinary {
        crate::HelperBinary {
            kind: crate::HelperKind::Ffmpeg,
            path: path.to_path_buf(),
            version: "test".into(),
            sha256: lock_and_hash(path).unwrap().1,
            companions: Vec::new(),
        }
    }

    fn opts(tag: &str) -> RunOptions {
        RunOptions::new(std::env::temp_dir().join(format!("voltget-helper-run-{tag}-{}", std::process::id())), Duration::from_secs(30), Arc::new(AtomicBool::new(false)))
    }

    /// A cancel that arrives while the helper runs is reported as a cancel
    /// even if the helper finishes before the watcher looks again: here the
    /// stand-in prints one line and exits at once, far inside the watcher's
    /// 100 ms, and the cancel is asked for when that line arrives.
    #[tokio::test]
    async fn a_cancel_asked_for_during_the_run_is_a_cancelled_run_however_fast_the_helper_ends() {
        let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let findstr = root.join("System32").join("findstr.exe");
        for round in 0..20 {
            let mut o = opts(&format!("fast-cancel-{round}"));
            o.stdin = Some(StdinSecret::new("one line\n"));
            let cancel = o.cancel.clone();
            let seen = Arc::new(AtomicBool::new(false));
            let saw = seen.clone();
            let on_stdout = move |_: &[u8]| {
                saw.store(true, Ordering::Relaxed);
                cancel.store(true, Ordering::Relaxed);
            };
            let got = run_streaming(&findstr, &[OsString::from("^")], &o, &on_stdout).await;
            assert!(seen.load(Ordering::Relaxed), "round {round}: the helper printed its line");
            assert!(matches!(got, Err(RunError::Cancelled)), "round {round}: {got:?}");
        }
        // Not asked to stop: the same helper's run is a finished run.
        let mut o = opts("fast-no-cancel");
        o.stdin = Some(StdinSecret::new("one line\n"));
        let out = run_streaming(&findstr, &[OsString::from("^")], &o, &|_| {}).await.unwrap();
        assert!(out.success(), "{out:?}");
    }

    /// Media helpers run below normal priority and inside a memory limit;
    /// the priority is what the helper itself sees, and a limit too small to
    /// start in stops it rather than letting it grow.
    #[tokio::test]
    async fn a_helper_runs_below_normal_priority_and_inside_its_memory_limit() {
        let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let ps = root.join("System32").join("WindowsPowerShell").join("v1.0").join("powershell.exe");
        let args: Vec<OsString> = ["-NoProfile", "-NonInteractive", "-Command", "(Get-Process -Id $PID).PriorityClass"].iter().map(OsString::from).collect();

        let mut o = opts("priority");
        o.priority = Priority::BelowNormal;
        o.memory_limit = Some(1024 * 1024 * 1024);
        let out = run(&ps, &args, &o).await.unwrap();
        assert!(out.success(), "{}", out.stderr_tail);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "BelowNormal");
        let out = run(&ps, &args, &opts("normal")).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "Normal", "the default is unchanged");

        let mut tight = opts("memory");
        tight.memory_limit = Some(8 * 1024 * 1024);
        let starved = run(&ps, &args, &tight).await;
        assert!(!starved.as_ref().is_ok_and(|o| o.success()), "8 MiB is not enough for PowerShell: {starved:?}");
    }

    /// A secret reaches the helper on stdin — not in its arguments, where any
    /// process can read it — and is never printed with the options.
    #[tokio::test]
    async fn a_secret_goes_in_on_stdin_and_never_appears_in_the_options() {
        let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        // findstr with "^" prints every line of its stdin.
        let findstr = root.join("System32").join("findstr.exe");
        let mut o = opts("stdin");
        o.stdin = Some(StdinSecret::new("hunter2-كلمة
"));
        assert!(!format!("{o:?}").contains("hunter2"), "{o:?}");
        let out = run(&findstr, &[OsString::from("^")], &o).await.unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains("hunter2"), "the helper did not receive it");

        // No stdin given: the helper sees an empty one and finishes, rather
        // than waiting for input nothing will send.
        let out = run(&findstr, &[OsString::from("^")], &opts("nostdin")).await.unwrap();
        assert!(out.stdout.is_empty());
    }

    #[tokio::test]
    async fn a_checked_helper_runs_and_a_changed_one_does_not() {
        let exe = stand_in("run");
        let bin = binary(&exe);
        let out = run_binary(&bin, &[OsString::from("/?")], &opts("run")).await.unwrap();
        assert!(out.exit_code.is_some(), "it started while held, and exited");

        // Changed after it was checked: refused, not run.
        let mut bytes = std::fs::read(&exe).unwrap();
        bytes.extend_from_slice(b"tampered");
        std::fs::write(&exe, bytes).unwrap();
        assert!(matches!(run_binary(&bin, &[], &opts("run")).await, Err(RunError::Changed)));
        let _ = std::fs::remove_dir_all(exe.parent().unwrap());
    }

    /// A shared FFmpeg build loads DLLs from its folder: a DLL replaced
    /// after the check stops the run exactly as a replaced executable does,
    /// and while a run holds them none can be replaced.
    #[tokio::test]
    async fn a_changed_companion_file_stops_the_run_and_a_held_one_cannot_change() {
        let exe = stand_in("companion");
        let dll = exe.parent().unwrap().join("avcodec-test.dll");
        std::fs::write(&dll, b"approved companion").unwrap();
        let mut bin = binary(&exe);
        bin.companions = vec![(dll.clone(), lock_and_hash(&dll).unwrap().1)];
        assert!(run_binary(&bin, &[OsString::from("/?")], &opts("companion")).await.is_ok());

        // Held: writing to the companion fails while the lock lives.
        let (held, _) = lock_and_hash(&dll).unwrap();
        assert!(std::fs::write(&dll, b"swapped").is_err(), "a held companion cannot be replaced");
        drop(held);

        std::fs::write(&dll, b"a different library").unwrap();
        assert!(matches!(run_binary(&bin, &[], &opts("companion")).await, Err(RunError::Changed)));
        std::fs::remove_file(&dll).unwrap();
        assert!(matches!(run_binary(&bin, &[], &opts("companion")).await, Err(RunError::Io(_))), "a missing companion is not run either");
        let _ = std::fs::remove_dir_all(exe.parent().unwrap());
    }

    /// A helper killed from outside mid-run (N-MED-01: FFmpeg killed
    /// mid-mux) is a failed run, reported at once, never a success and
    /// never a wait for the timeout.
    #[tokio::test]
    async fn a_helper_killed_mid_run_is_a_failure_reported_at_once() {
        let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let dir = std::env::temp_dir().join(format!("voltget-helper-kill-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A name no other process has, so only this one is killed.
        let image = format!("voltget-killme-{}.exe", std::process::id());
        let exe = dir.join(&image);
        std::fs::copy(root.join("System32").join("ping.exe"), &exe).unwrap();
        let o = opts("kill");
        let task = tokio::spawn(async move { run(&exe, &["-n".into(), "60".into(), "127.0.0.1".into()], &o).await });
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!task.is_finished(), "the stand-in was still running");
        let killed = Instant::now();
        let status = std::process::Command::new(root.join("System32").join("taskkill.exe")).args(["/F", "/IM", &image]).output().unwrap();
        assert!(status.status.success(), "{}", String::from_utf8_lossy(&status.stderr));
        let out = tokio::time::timeout(Duration::from_secs(10), task).await.expect("reported at once").unwrap().expect("a run that ended");
        assert!(!out.success(), "a killed helper is not a success: {:?}", out.exit_code);
        assert!(killed.elapsed() < Duration::from_secs(5), "{:?}", killed.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn while_held_the_file_cannot_be_written_renamed_or_deleted() {
        let exe = stand_in("lock");
        let (held, _) = lock_and_hash(&exe).unwrap();
        assert!(std::fs::OpenOptions::new().write(true).open(&exe).is_err(), "no writing");
        assert!(std::fs::remove_file(&exe).is_err(), "no deleting");
        assert!(std::fs::rename(&exe, exe.with_extension("moved")).is_err(), "no renaming");
        // Reading (as Windows does to start it) is still allowed.
        assert!(std::fs::File::open(&exe).is_ok());
        drop(held);
        assert!(std::fs::OpenOptions::new().write(true).open(&exe).is_ok(), "released afterwards");
        let _ = std::fs::remove_dir_all(exe.parent().unwrap());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    fn opts(tag: &str) -> RunOptions {
        RunOptions::new(std::env::temp_dir().join(format!("voltget-helper-run-{tag}-{}", std::process::id())), Duration::from_secs(30), Arc::new(AtomicBool::new(false)))
    }

    /// The shell, by its real path (`/bin/sh` is usually a link, and links are refused).
    fn sh() -> PathBuf {
        std::fs::canonicalize("/bin/sh").unwrap()
    }

    fn script(s: &str) -> Vec<OsString> {
        vec![OsString::from("-c"), OsString::from(s)]
    }

    fn binary(path: &Path) -> crate::HelperBinary {
        crate::HelperBinary {
            kind: crate::HelperKind::Ffmpeg,
            path: path.to_path_buf(),
            version: "test".into(),
            sha256: lock_and_hash(path).unwrap().1,
            companions: Vec::new(),
        }
    }

    /// A copy of the shell in a folder of the test's own.
    fn stand_in(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("voltget-helper-lock-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("stand-in");
        std::fs::copy(sh(), &exe).unwrap();
        exe
    }

    /// `/proc/<pid>/stat`: the pid, and the fields after the command name
    /// (0 state, 1 ppid, 2 process group, ..., 16 nice).
    fn stat(line: &str) -> (String, Vec<String>) {
        let pid = line.split_whitespace().next().unwrap().to_string();
        let rest = &line[line.rfind(')').unwrap() + 1..];
        (pid, rest.split_whitespace().map(String::from).collect())
    }

    /// "Max data size" in `/proc/<pid>/limits`: (soft, hard).
    fn data_limits(limits: &str) -> (String, String) {
        let line = limits.lines().find(|l| l.starts_with("Max data size")).unwrap();
        let v: Vec<&str> = line.split_whitespace().collect();
        (v[3].to_string(), v[4].to_string())
    }

    /// Gone, or a zombie nobody has reaped yet: either way not running.
    fn ended(pid: &str) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(s) => stat(&s).1.first().map(String::as_str) == Some("Z"),
            Err(_) => true,
        }
    }

    async fn ends_soon(pid: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if ended(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        ended(pid)
    }

    /// An approved helper sees a private home and temporary folder, UTF-8,
    /// and a PATH that names nothing.
    #[tokio::test]
    async fn a_helper_gets_a_private_home_and_temp_utf8_and_no_path() {
        let o = opts("env");
        let out = run_binary(&binary(&sh()), &script(r#"printf '%s|%s|%s|%s' "$HOME" "$TMPDIR" "$LANG" "$PATH""#), &o).await.unwrap();
        assert!(out.success(), "{}", out.stderr_tail);
        let t = o.temp_dir.display();
        assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{t}|{t}|C.UTF-8|{}", linux::NO_PATH));
        let _ = std::fs::remove_dir_all(&o.temp_dir);
    }

    /// The helper leads its own process group, runs below VoltGet's
    /// priority when asked, and inside its memory limit; the defaults are
    /// unchanged.
    #[tokio::test]
    async fn a_helper_leads_its_own_group_below_normal_priority_inside_its_memory_limit() {
        let probe = script(r#"IFS= read -r s < /proc/self/stat; echo "$s"; while IFS= read -r l; do case "$l" in "Max data size"*) echo "$l";; esac; done < /proc/self/limits"#);
        let own = stat(&std::fs::read_to_string("/proc/self/stat").unwrap()).1;
        let own_nice: i32 = own[16].parse().unwrap();

        let mut o = opts("priority");
        o.priority = Priority::BelowNormal;
        o.memory_limit = Some(1024 * 1024 * 1024);
        let out = run(&sh(), &probe, &o).await.unwrap();
        assert!(out.success(), "{}", out.stderr_tail);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let (pid, fields) = stat(text.lines().next().unwrap());
        assert_eq!(fields[2], pid, "the helper leads its own process group");
        assert_eq!(fields[16].parse::<i32>().unwrap(), (own_nice + linux::BELOW_NORMAL_NICE).min(19));
        let own_limits = data_limits(&std::fs::read_to_string("/proc/self/limits").unwrap());
        // 1 GiB, or less when this process may not have that much anyway.
        let want = match own_limits.1.parse::<u64>() {
            Ok(hard) if hard < 1024 * 1024 * 1024 => hard.to_string(),
            _ => (1024u64 * 1024 * 1024).to_string(),
        };
        assert_eq!(data_limits(&text), (want.clone(), want), "the memory limit holds for the helper");

        let out = run(&sh(), &probe, &opts("normal")).await.unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let (pid, fields) = stat(text.lines().next().unwrap());
        assert_eq!(fields[2], pid);
        assert_eq!(fields[16].parse::<i32>().unwrap(), own_nice, "the default priority is unchanged");
        assert_eq!(data_limits(&text), own_limits, "no limit by default");
    }

    /// Cancelling ends what the helper started too, as a job object does on
    /// Windows (yt-dlp_linux is a bootloader that starts a second process).
    #[tokio::test]
    async fn cancel_ends_the_whole_process_group() {
        let o = opts("tree");
        let flag = o.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            flag.store(true, Ordering::Relaxed);
        });
        let r = run(&sh(), &script(r#"/bin/sleep 60 & echo $! > "$TMPDIR/child"; wait"#), &o).await;
        assert!(matches!(r, Err(RunError::Cancelled)), "{r:?}");
        let child = std::fs::read_to_string(o.temp_dir.join("child")).unwrap();
        assert!(ends_soon(child.trim()).await, "the helper's own child survived the cancellation");
        let _ = std::fs::remove_dir_all(&o.temp_dir);
    }

    /// A run that is dropped (its job abandoned) ends the whole group too.
    #[tokio::test]
    async fn a_dropped_run_ends_the_whole_process_group() {
        let o = opts("drop");
        let marker = o.temp_dir.join("child");
        let task = tokio::spawn(async move { run(&sh(), &script(r#"/bin/sleep 60 & echo $! > "$TMPDIR/child"; wait"#), &o).await });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !std::fs::read_to_string(&marker).is_ok_and(|s| s.ends_with('\n')) {
            assert!(Instant::now() < deadline, "the stand-in never started its child");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        task.abort();
        let _ = task.await;
        let child = std::fs::read_to_string(&marker).unwrap();
        assert!(ends_soon(child.trim()).await, "the helper's own child survived the dropped run");
        let _ = std::fs::remove_dir_all(marker.parent().unwrap());
    }

    /// What runs is the descriptor that was hashed: removing the name after
    /// the check does not stop it, and nothing is looked up by name again.
    #[tokio::test]
    async fn the_hashed_descriptor_is_what_runs() {
        let exe = stand_in("fd");
        let (held, _) = lock_and_hash(&exe).unwrap();
        std::fs::remove_file(&exe).unwrap();
        let program = linux::descriptor_path(&held).unwrap();
        let mut tries = 0;
        let out = loop {
            // A copy just written can be "busy" for a moment while another
            // test's fork still holds the writer (ETXTBSY).
            match run_inner(&program, Some(exe.as_os_str()), true, &script("echo ran"), &opts("fd"), &|_| {}).await {
                Err(RunError::Spawn(e)) if e.raw_os_error() == Some(libc::ETXTBSY) && tries < 5 => tries += 1,
                other => break other.unwrap(),
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ran");
        drop(held);
        let _ = std::fs::remove_dir_all(exe.parent().unwrap());
    }

    /// A changed helper is refused, and so is one reached through a link.
    #[tokio::test]
    async fn a_changed_or_linked_helper_is_not_run() {
        let exe = stand_in("changed");
        let bin = binary(&exe);
        let link = exe.with_file_name("link");
        std::os::unix::fs::symlink(&exe, &link).unwrap();
        let linked = crate::HelperBinary { path: link.clone(), ..bin.clone() };
        assert!(matches!(run_binary(&linked, &script("true"), &opts("changed")).await, Err(RunError::Io(_))), "a link is never followed");

        use std::io::Write;
        std::fs::OpenOptions::new().append(true).open(&exe).unwrap().write_all(b"tampered").unwrap();
        assert!(matches!(run_binary(&bin, &script("true"), &opts("changed")).await, Err(RunError::Changed)));
        let _ = std::fs::remove_dir_all(exe.parent().unwrap());
    }
}
