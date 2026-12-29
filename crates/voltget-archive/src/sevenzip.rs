// SPDX-License-Identifier: AGPL-3.0-only
//! The 7-Zip adapter. Everything 7-Zip-shaped stops here.
//!
//! Above this module an archive has a format, entries, a state, a percentage
//! and a normalised error. Inside it there are switches, `-slt` fields,
//! backspace-separated progress tokens and exit codes, and none of that is
//! visible from anywhere else.
//!
//! # Which 7-Zip
//!
//! Never `PATH`. `PATH` is writable by the user's own profile and by every
//! installer that ever ran, so a lookup there is a lookup for whatever got
//! there last. [`locate`] asks four deterministic places instead, in order:
//!
//! 1. `VOLTGET_SEVENZIP`, in development builds only, so QA can point at a
//!    particular copy.
//! 2. `7-Zip\7z.exe` beside VoltGet's own executable — the copy the
//!    installer places, when it does.
//! 3. The path 7-Zip's own installer recorded in the registry
//!    (`HKLM\SOFTWARE\7-Zip`, its 32-bit view, and `HKCU`).
//! 4. `%ProgramFiles%` and `%ProgramFiles(x86)%`.
//!
//! Whatever is found must be an absolute path to a regular file (not a
//! symlink or reparse point), and must then say what it is: the banner is
//! read and has to name 7-Zip and a version at or above [`MIN_VERSION`],
//! which is where the output-control switches this adapter depends on
//! arrived. A copy that fails any of that is reported as unavailable with
//! the reason, rather than run.
//!
//! The console build (`7z.exe`, beside its `7z.dll`) is what VoltGet wants.
//! The reduced builds read fewer formats — `7za.exe` cannot read RAR at all —
//! and nothing here notices until an extraction fails, so a build that is
//! missing formats is a packaging problem, not a runtime one.
//!
//! ## Linux
//!
//! Still never `PATH`. The places, in order: `7-Zip/7zz` and then `7-Zip/7z`
//! beside VoltGet's executable, then the distributions' fixed paths
//! ([`SYSTEM_PATHS`]: `/usr/bin/7zz`, `/usr/lib/7zip/7zz`, `/usr/lib/7zip/7z`,
//! `/usr/lib/p7zip/7z`, `/usr/bin/7z`). Each is tried in turn until one
//! passes the banner check, and the first refusal is what is reported.
//!
//! A system path is used only when the file and every folder above it are
//! owned by root and writable by nobody else: otherwise whoever could write
//! there could choose what VoltGet runs. A link at a system path (Debian's
//! `/usr/bin/7z` may be one, through `/etc/alternatives`) is followed only
//! to a file that passes the same check, and the file it ends at is what is
//! run. A copy beside VoltGet, and one the user chose, must be a plain file,
//! as on Windows: a link there is refused.
//!
//! The version floor is higher on Linux ([`min_version`]: 21.07, the first
//! stable 7-Zip with its own Linux build, `7zz`). p7zip 16.02, the last
//! p7zip, passes the 16.02 floor but is refused there: it creates the links
//! a tar holds whatever `-snl-` says (its own link code runs from the
//! entry's mode bits), it reads names through the C locale the cleared
//! environment leaves it, so `-sccUTF-8` does not make non-ASCII names
//! survive, and it is unmaintained. The refusal names the version, so the
//! fix ("install the `7zip` package") is plain.
//!
//! # The switches, and why each one is there
//!
//! | switch | why |
//! |--------|-----|
//! | `x` | keep the paths inside the archive; `e` would flatten them |
//! | `-o<dir>` | the destination. One argument, no space, absolute |
//! | `-y` | answer every prompt yes — with no console there is nobody to ask |
//! | `-sccUTF-8` | make the listing UTF-8, and the password read on stdin. Without it non-ASCII names come back as `_`, an Arabic archive is unreadable, and a non-ASCII password never matches |
//! | `-snl-` | never create a symlink. Belt to [`crate::safety`]'s braces: a `.tar` with a symlink to `C:\Windows\System32` really does produce a live reparse point without this |
//! | `-bsp1` | progress on stdout, which is how extraction has a percentage |
//! | `-bse1` | errors on stdout too, so one stream carries the whole story in order |
//! | `-ao…` | what to do about a file that is already there |
//! | `--` | stop reading switches, so an archive called `-x` is an archive |
//!
//! There is no shell anywhere: the arguments are an array handed to the OS,
//! so a path with spaces, Arabic, or a quote in it is just a path.
//!
//! # The password
//!
//! **Never an argument.** A process's command line can be read by any other
//! process of the same user (and by administrators), so `-p<password>` would
//! show the password to anything that lists processes. It is written to
//! 7-Zip's stdin instead, one line, and stdin is then closed. With no `-p`,
//! 7-Zip asks "Enter password" when an archive needs one and reads the
//! answer from stdin, which works when stdin is a pipe (checked against
//! 7-Zip 22.01: header-encrypted 7z, per-file ZIP, listing and extraction,
//! and a non-ASCII password under `-sccUTF-8`).
//!
//! stdin is **always** a pipe, with an empty line when there is no password.
//! A 7-Zip that wants a password then reads an empty one and fails as a
//! wrong password, which is reported as "needs a password". It never waits
//! for a console that nobody will answer, the reason `-p` used to be passed
//! even when empty. A password with a line break cannot be sent this way
//! and is refused.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_helpers::process::{self, RunOptions, RunOutput, StdinSecret};

use crate::limits::Limits;
use crate::{
    ArchiveEngine, ArchiveEntry, ArchiveError, ArchiveInfo, ArchiveTask, Availability, ConflictPolicy, ExtractionProgress,
    ExtractionRequest, ExtractionResult, Fut,
};

/// The oldest 7-Zip whose output this adapter understands. `-bsp1`, `-bse1`
/// and `-sccUTF-8` all date from the 15.x–16.x line; 16.02 is the first
/// long-lived release with all three.
pub const MIN_VERSION: (u32, u32) = (16, 2);

/// The oldest 7-Zip used on Linux: 21.07, the first stable release with an
/// official Linux build. See "Linux" in the module docs for why p7zip 16.02
/// is not enough there.
pub const MIN_VERSION_LINUX: (u32, u32) = (21, 7);

/// The version floor on this system: [`MIN_VERSION_LINUX`] on Linux,
/// [`MIN_VERSION`] elsewhere.
pub fn min_version() -> (u32, u32) {
    if cfg!(target_os = "linux") {
        MIN_VERSION_LINUX
    } else {
        MIN_VERSION
    }
}

/// Linux: where the distributions put 7-Zip, in the order they are tried.
/// Fixed absolute paths, never `PATH`; each must pass the root-owned check
/// before it is run (the module docs).
pub const SYSTEM_PATHS: [&str; 5] = ["/usr/bin/7zz", "/usr/lib/7zip/7zz", "/usr/lib/7zip/7z", "/usr/lib/p7zip/7z", "/usr/bin/7z"];

/// Whether `name` is the file name of a 7-Zip console program a user may
/// choose: `7z.exe` on Windows (any case); `7zz` or `7z` on Linux.
pub fn is_console_name(name: &std::ffi::OsStr) -> bool {
    if cfg!(target_os = "linux") {
        name == "7zz" || name == "7z"
    } else {
        name.to_string_lossy().eq_ignore_ascii_case("7z.exe")
    }
}

/// How long one call may take. Inspecting is quick; a 100 GB extraction over
/// a slow disk is not, and the cap is there to end a hang, not to hurry
/// anything.
const INSPECT_TIMEOUT: Duration = Duration::from_secs(300);
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(12 * 3600);

/// How often a running extraction is looked at (`Watch`). Short, because
/// 7-Zip goes on writing until it has been seen and ended, which takes up to
/// 100 ms more (`process`). What lands in between comes out of
/// [`Limits::space_margin`], and that is what keeps the disk from filling.
const WATCH_EVERY: Duration = Duration::from_millis(20);

/// 7-Zip, as VoltGet drives it.
pub struct SevenZip {
    /// Where the executable is, or why there is none.
    found: Result<Found, String>,
    /// A private working directory for the process: its `TEMP`, and its
    /// current directory. Nothing is extracted here.
    scratch: PathBuf,
}

#[derive(Debug, Clone)]
struct Found {
    path: PathBuf,
    version: String,
}

impl std::fmt::Debug for SevenZip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SevenZip").field("found", &self.found).finish()
    }
}

impl SevenZip {
    /// Look for 7-Zip and check what was found. Does not extract anything.
    pub async fn discover(scratch: impl Into<PathBuf>) -> Self {
        let scratch = scratch.into();
        #[cfg(not(target_os = "linux"))]
        let found = match locate() {
            Some(path) => verify(&path, &scratch).await.map(|version| Found { path, version }),
            None => Err("7-Zip was not found".to_string()),
        };
        // Linux: every place in turn, until one passes; a refused copy does
        // not hide a good one further down (the module docs).
        #[cfg(target_os = "linux")]
        let found = {
            let mut first_problem: Option<String> = None;
            let mut found = None;
            for candidate in candidates() {
                let path = match checked(&candidate) {
                    Ok(path) => path,
                    Err(None) => continue,
                    Err(Some(why)) => {
                        first_problem.get_or_insert(why);
                        continue;
                    }
                };
                match verify(&path, &scratch).await {
                    Ok(version) => {
                        found = Some(Found { path, version });
                        break;
                    }
                    Err(why) => {
                        first_problem.get_or_insert(why);
                    }
                }
            }
            found.ok_or_else(|| first_problem.unwrap_or_else(|| "7-Zip was not found".to_string()))
        };
        Self { found, scratch }
    }

    /// A named executable, without searching. For tests, and for a build that
    /// carries its own copy.
    pub async fn at(path: impl Into<PathBuf>, scratch: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let scratch = scratch.into();
        let found = verify(&path, &scratch).await.map(|version| Found { path, version });
        Self { found, scratch }
    }

    fn binary(&self) -> Result<&Found, ArchiveError> {
        self.found.as_ref().map_err(|_| ArchiveError::Unavailable)
    }

    fn options(&self, timeout: Duration, cancel: Arc<AtomicBool>, password: Option<&str>) -> Result<RunOptions, ArchiveError> {
        Ok(RunOptions {
            // Enough for a very long listing; progress tokens are small and
            // this is the flood guard, not a budget.
            max_stdout: 64 * 1024 * 1024,
            stdin: Some(password_line(password)?),
            ..RunOptions::new(self.scratch.clone(), timeout, cancel)
        })
    }

    async fn list(&self, task: &ArchiveTask, password: Option<&str>) -> Result<ArchiveInfo, ArchiveError> {
        let bin = self.binary()?;
        let mut args: Vec<OsString> = vec!["l".into(), "-slt".into()];
        args.extend(common_switches());
        args.push("--".into());
        args.push(task.first().into());
        let opts = self.options(INSPECT_TIMEOUT, Arc::new(AtomicBool::new(false)), password)?;
        let out = run(&bin.path, &args, &opts).await?;
        let text = String::from_utf8_lossy(&out.stdout);
        if !out.success() {
            return Err(classify_output(&text, &out.stderr_tail, password.is_some()));
        }
        parse_listing(&text)
    }
}

impl ArchiveEngine for SevenZip {
    fn id(&self) -> &'static str {
        "7-zip"
    }

    fn availability(&self) -> Fut<'_, Availability> {
        Box::pin(async move {
            Ok(match &self.found {
                Ok(f) => Availability {
                    path: Some(f.path.to_string_lossy().into_owned()),
                    version: Some(f.version.clone()),
                    problem: None,
                },
                Err(why) => Availability { path: None, version: None, problem: Some(why.clone()) },
            })
        })
    }

    fn inspect<'a>(&'a self, task: &'a ArchiveTask, password: Option<&'a str>) -> Fut<'a, ArchiveInfo> {
        Box::pin(async move {
            let mut info = self.list(task, password).await?;
            if let Some(missing) = &info.missing_volume {
                return Err(ArchiveError::MissingVolume(missing.clone()));
            }
            // Give the unnamed member of a stream format the name 7-Zip will
            // write it under. Without this a perfectly good `.bz2` or `.xz`
            // listed as nothing at all and came back `NotAnArchive`.
            if task.format.is_single_stream() {
                let member = stream_member(task);
                for entry in info.entries.iter_mut().filter(|e| e.path.is_empty()) {
                    entry.path.clone_from(&member);
                }
            }
            // A listing that read fine but holds nothing, or holds something
            // that cannot be named, is not an archive this adapter can use.
            if info.entries.is_empty() || info.entries.iter().any(|e| e.path.is_empty()) {
                return Err(ArchiveError::NotAnArchive);
            }
            Ok(info)
        })
    }

    fn extract<'a>(
        &'a self,
        req: ExtractionRequest<'a>,
        on_progress: &'a (dyn Fn(ExtractionProgress) + Send + Sync),
    ) -> Fut<'a, ExtractionResult> {
        Box::pin(async move {
            let bin = self.binary()?;
            let compressed = req.task.compressed_bytes();
            let result = self.run_extract(bin, req.task.first(), &req, 0, on_progress).await?;
            // A single-stream member's size is what its header claims (a
            // gzip's ISIZE, nothing at all for bzip2): what was written is
            // held to the limits, whatever the listing said (O-ARC-D3).
            // `Watch` did so on the way; this is the whole of it.
            held_to_limits(req.destination, &req.limits, compressed, 0)?;

            // A `.tar.gz` is a tar inside a compressor: the first pass leaves
            // the tar, and the files are inside that. Two passes, one task,
            // and the Core never learns that the intermediate existed.
            if req.task.format.is_single_stream() {
                if let Some(inner) = lone_tar(req.destination) {
                    let nested = ArchiveTask {
                        format: crate::ArchiveFormat::Tar,
                        volumes: vec![inner.clone()],
                        stem: req.task.stem.clone(),
                    };
                    // The tar is an archive like any other: listed, every
                    // entry vetted and the whole checked against the limits
                    // before a byte of it is written (O-ARC-D3).
                    let listing = self.list(&nested, None).await?;
                    crate::safety::vet(&listing)?;
                    // The tar stays until its contents are out, so its room
                    // is not free for them.
                    req.limits.check(req.task, &listing, voltget_core::disk::free_space(req.destination))?;
                    let tar = nested.compressed_bytes();
                    let second = self.run_extract(bin, &nested.volumes[0], &req, tar, on_progress).await?;
                    held_to_limits(req.destination, &req.limits, compressed, tar)?;
                    // Only once the tar's own contents are out, so a failure
                    // leaves the user something rather than nothing.
                    std::fs::remove_file(&inner).map_err(|e| ArchiveError::Engine(e.to_string()))?;
                    return Ok(second);
                }
            }
            Ok(result)
        })
    }
}

impl SevenZip {
    /// `beside`: bytes in the destination that do not come out of this run
    /// (the tar of a `.tar.gz`, while its contents are extracted).
    async fn run_extract(
        &self,
        bin: &Found,
        archive: &Path,
        req: &ExtractionRequest<'_>,
        beside: u64,
        on_progress: &(dyn Fn(ExtractionProgress) + Send + Sync),
    ) -> Result<ExtractionResult, ArchiveError> {
        let mut destination = OsString::from("-o");
        destination.push(req.destination);

        let mut args: Vec<OsString> = vec!["x".into(), destination, "-y".into()];
        args.extend(common_switches());
        args.push("-bsp1".into());
        args.push(
            match req.conflict {
                ConflictPolicy::Rename => "-aou",
                ConflictPolicy::Skip => "-aos",
                ConflictPolicy::Overwrite => "-aoa",
            }
            .into(),
        );
        args.push("--".into());
        args.push(archive.into());

        // The tokens arrive split across pipe reads, so the tail of one read
        // is kept and joined to the head of the next.
        let pending = Mutex::new(String::new());
        let on_chunk = move |chunk: &[u8]| {
            let mut buf = pending.lock().expect("progress buffer");
            buf.push_str(&String::from_utf8_lossy(chunk));
            // 7-Zip rewrites its progress in place: every token ends at a
            // carriage return, and a newline ends an ordinary line.
            let last = buf.rfind(['\r', '\n']);
            let Some(cut) = last else { return };
            let complete: String = buf.drain(..=cut).collect();
            if let Some(p) = last_percent(&complete) {
                on_progress(ExtractionProgress { permille: p });
            }
        };

        // `stop` ends 7-Zip, for the user's cancel and for a limit alike.
        let stop = Arc::new(AtomicBool::new(req.cancel.load(Ordering::Relaxed)));
        let opts = self.options(EXTRACT_TIMEOUT, stop.clone(), req.password)?;
        let (running, ended) = mpsc::channel::<()>();
        let watch = Watch {
            root: req.destination.to_path_buf(),
            limits: req.limits,
            compressed: req.task.compressed_bytes(),
            beside,
            cancel: req.cancel.clone(),
            stop,
            ended,
        };
        let watching = tokio::task::spawn_blocking(move || watch.run());
        let out = process::run_streaming(&bin.path, &args, &opts, &on_chunk).await;
        // Waited for: on Windows a folder it is still reading could be
        // neither moved nor removed.
        drop(running);
        let passed = watching.await.map_err(|e| ArchiveError::Engine(e.to_string()))?;
        // A cancellation races the exit code: the process is killed, so it
        // fails, and that is not something to report as a failure.
        if req.cancel.load(Ordering::Relaxed) {
            return Err(ArchiveError::Cancelled);
        }
        if let Some(limit) = passed {
            return Err(limit);
        }
        let out = match out {
            Ok(o) => o,
            Err(process::RunError::Cancelled) => return Err(ArchiveError::Cancelled),
            Err(e) => return Err(ArchiveError::Engine(e.to_string())),
        };
        let text = String::from_utf8_lossy(&out.stdout);
        if !out.success() {
            return Err(classify_output(&text, &out.stderr_tail, req.password.is_some()));
        }
        on_progress(ExtractionProgress { permille: 1000 });
        Ok(summary(&text))
    }
}

/// Holds an extraction to the limits while 7-Zip writes it (A-11). 7-Zip has
/// no limit of its own to be given, and a small archive whose listing says
/// nothing, or lies, would otherwise be measured only once the disk held it.
struct Watch {
    root: PathBuf,
    limits: Limits,
    /// The archive's own size, and what of `root` did not come out of it.
    compressed: u64,
    beside: u64,
    /// The user's cancel, and what ends the run.
    cancel: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    /// Closed once the run has ended.
    ended: mpsc::Receiver<()>,
}

impl Watch {
    /// Look until the run has ended, or end it: for the user's cancel, or
    /// for the limit that is returned.
    fn run(self) -> Option<ArchiveError> {
        let passed = self.until_stopped();
        self.stop.store(true, Ordering::Relaxed);
        passed
    }

    fn until_stopped(&self) -> Option<ArchiveError> {
        let (mut written, mut due) = (0u64, Instant::now());
        loop {
            if let Err(over) = self.ask(WATCH_EVERY, written) {
                return over;
            }
            if Instant::now() < due {
                continue;
            }
            let started = Instant::now();
            let mut asked = started;
            let counted: Result<(u64, usize), Option<ArchiveError>> = count(&self.root, |bytes, files| {
                // A long count does not keep the rest waiting.
                if asked.elapsed() >= WATCH_EVERY {
                    self.ask(Duration::ZERO, written.max(bytes))?;
                    asked = Instant::now();
                }
                self.limits.bounds(bytes, files, bytes.saturating_sub(self.beside), self.compressed).map_err(Some)
            });
            match counted {
                Ok((bytes, _)) => written = bytes,
                Err(over) => return over,
            }
            // Thousands of files take a while to count: a fifth of the time
            // at most goes into it.
            due = Instant::now() + started.elapsed() * 4;
        }
    }

    /// What is quick to ask, after `wait`. An error ends the watch: with the
    /// limit when the disk has too little room left, with nothing when the
    /// run is over or the user has cancelled it.
    fn ask(&self, wait: Duration, written: u64) -> Result<(), Option<ArchiveError>> {
        if self.ended.recv_timeout(wait) != Err(mpsc::RecvTimeoutError::Timeout) || self.cancel.load(Ordering::Relaxed) {
            return Err(None);
        }
        let margin = self.limits.space_margin;
        match voltget_core::disk::free_space(&self.root) {
            // Counted as before the extraction: what it has written so far
            // was free, and is needed.
            Some(free) if free < margin => {
                Err(Some(ArchiveError::NotEnoughSpace { needed: written.saturating_add(margin), free: written.saturating_add(free) }))
            }
            _ => Ok(()),
        }
    }
}

/// Switches every call shares. See the table at the top of the module. The
/// password is not among them: see "The password" there.
fn common_switches() -> Vec<OsString> {
    vec!["-sccUTF-8".into(), "-snl-".into(), "-bse1".into()]
}

/// What 7-Zip reads on stdin: the password and a line break, or just the
/// line break. See "The password" at the top of the module.
fn password_line(password: Option<&str>) -> Result<StdinSecret, ArchiveError> {
    let password = password.unwrap_or("");
    if password.contains(['\r', '\n', '\0']) {
        // 7-Zip reads one line; there is no way to send this one.
        return Err(ArchiveError::WrongPassword);
    }
    Ok(StdinSecret::new(format!("{password}\n")))
}

async fn run(exe: &Path, args: &[OsString], opts: &RunOptions) -> Result<RunOutput, ArchiveError> {
    process::run(exe, args, opts).await.map_err(|e| match e {
        process::RunError::Cancelled => ArchiveError::Cancelled,
        other => ArchiveError::Engine(other.to_string()),
    })
}

/// The last percentage in a run of 7-Zip's in-place progress output.
///
/// It writes tokens like `\r 52% 2 - file.bin\r`, several per read. Only the
/// newest matters, and the rest of the token — a file counter and the name
/// of the entry being written — is deliberately dropped: it is the engine's
/// text, it is not translated, and the name in it comes from the archive.
fn last_percent(text: &str) -> Option<u16> {
    text.split(['\r', '\n'])
        .rev()
        .find_map(|token| {
            let t = token.trim_start();
            let digits: String = t.chars().take_while(char::is_ascii_digit).collect();
            if digits.is_empty() || !t[digits.len()..].starts_with('%') {
                return None;
            }
            digits.parse::<u32>().ok()
        })
        .map(|percent| (percent.min(100) * 10) as u16)
}

/// `Files:` and `Size:` from the tail of a successful run.
fn summary(text: &str) -> ExtractionResult {
    let field = |name: &str| -> u64 {
        text.lines()
            .rev()
            .find_map(|l| l.trim().strip_prefix(name).map(|v| v.trim().to_string()))
            .and_then(|v| v.split_whitespace().next().and_then(|n| n.parse().ok()))
            .unwrap_or(0)
    };
    ExtractionResult { files: field("Files:"), bytes: field("Size:") }
}

/// 7-Zip's `l -slt` output, as entries.
///
/// The format is blocks of `Key = Value` separated by blank lines, with the
/// archive's own block first and `----------` in front of the entries.
fn parse_listing(text: &str) -> Result<ArchiveInfo, ArchiveError> {
    let mut info = ArchiveInfo::default();
    let mut in_entries = false;
    let mut current: Option<ArchiveEntry> = None;

    for line in text.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.starts_with("----------") {
            in_entries = true;
            continue;
        }
        let Some((key, value)) = trimmed.split_once(" = ") else {
            // A blank line, or one of the banner's, ends the block.
            if trimmed.trim().is_empty() {
                if let Some(e) = current.take() {
                    info.entries.push(e);
                }
            }
            continue;
        };
        let key = key.trim();
        let value = value.trim();

        if !in_entries {
            match key {
                "Volumes" => info.volumes = value.parse().ok(),
                // The header carries a missing volume as an error field,
                // which is the only warning before extraction half-works.
                "ERROR" => {
                    if let Some(name) = value.strip_prefix("Missing volume : ") {
                        info.missing_volume = Some(name.to_string());
                    }
                }
                _ => {}
            }
            continue;
        }

        if key == "Path" {
            if let Some(e) = current.take() {
                info.entries.push(e);
            }
            current = Some(ArchiveEntry {
                path: value.to_string(),
                is_dir: false,
                is_link: false,
                size: 0,
                encrypted: false,
            });
            continue;
        }
        // A single-stream archive's member need not have a `Path` of its
        // own: bzip2 and xz never name it and gzip only does when its header
        // carries a name, but 7-Zip prints the block regardless. Start an
        // unnamed entry so the block is not dropped on the floor; whoever
        // knows the archive's own name fills the name in.
        if current.is_none() {
            current = Some(ArchiveEntry { path: String::new(), is_dir: false, is_link: false, size: 0, encrypted: false });
        }
        let Some(entry) = current.as_mut() else { continue };
        match key {
            "Size" => entry.size = value.parse().unwrap_or(0),
            "Folder" => entry.is_dir = value == "+",
            "Encrypted" => entry.encrypted = value == "+",
            // A Windows-side archive reports the directory bit and the
            // reparse bit in `Attributes`; a tar or a 7z made on Unix
            // reports a mode string and a link target instead. Both are
            // read, because both turn up.
            "Attributes" => {
                let attributes = value.trim();
                if attributes.starts_with('D') {
                    entry.is_dir = true;
                }
                if attributes.starts_with('L') || attributes.contains("_L") {
                    entry.is_link = true;
                }
                if let Some(bits) = attributes.split_whitespace().last().and_then(|h| u32::from_str_radix(h, 16).ok()) {
                    // FILE_ATTRIBUTE_DIRECTORY and FILE_ATTRIBUTE_REPARSE_POINT.
                    entry.is_dir |= bits & 0x10 != 0;
                    entry.is_link |= bits & 0x400 != 0;
                }
            }
            "Mode" => {
                if value.starts_with('l') {
                    entry.is_link = true;
                }
                if value.starts_with('d') {
                    entry.is_dir = true;
                }
            }
            // Both link fields are printed for every entry of a format
            // that has them, and left empty when the entry is not one. A
            // hard link counts: 7-Zip creates a real one, `-snl-` does not
            // cover it, and `-snh-` is accepted on extraction but does
            // nothing -- measured against 22.01, not assumed.
            "Symbolic Link" | "Hard Link" if !value.is_empty() => {
                entry.is_link = true;
            }
            _ => {}
        }
    }
    if let Some(e) = current.take() {
        info.entries.push(e);
    }
    Ok(info)
}

/// 7-Zip's diagnostics, as one of VoltGet's errors.
///
/// Matched on the phrases 7-Zip prints rather than on exit codes, because the
/// codes are coarse: a wrong password, a corrupt archive and a full disk are
/// all exit 2. The text is English whatever the system language, since the
/// console build does not translate these.
fn classify_output(stdout: &str, stderr: &str, had_password: bool) -> ArchiveError {
    let text = format!("{stdout}\n{stderr}");
    let has = |needle: &str| text.contains(needle);

    if has("Wrong password") || has("Wrong Password") {
        // "Cannot open encrypted archive. Wrong password?" with no password
        // supplied means one is needed, not that the one given was wrong.
        return if had_password { ArchiveError::WrongPassword } else { ArchiveError::PasswordRequired };
    }
    if let Some(rest) = text.split("Missing volume : ").nth(1) {
        let name = rest.lines().next().unwrap_or("").trim();
        return ArchiveError::MissingVolume(name.to_string());
    }
    if has("Is not archive") || has("Can not open the file as archive") || has("Cannot open the file as archive") {
        return ArchiveError::NotAnArchive;
    }
    if has("CRC Failed") || has("Data Error") || has("Unexpected end of archive") || has("Headers Error") {
        return ArchiveError::Corrupt;
    }
    if has("There is not enough space on the disk") || has("not enough space") || has("No space left on device") {
        return ArchiveError::NotEnoughSpace { needed: 0, free: 0 };
    }
    if has("Access is denied") || has("access is denied") {
        return ArchiveError::AccessDenied;
    }
    if has("Can not open output file") || has("Cannot open output file") {
        return ArchiveError::OutputConflict;
    }
    if has("Cannot open the file as") {
        return ArchiveError::NotAnArchive;
    }
    // Everything unrecognised keeps 7-Zip's own last error line, which is
    // where an engine change would first show up.
    let detail = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with("ERROR") || l.starts_with("Open ERROR"))
        .unwrap_or("")
        .to_string();
    ArchiveError::Engine(if detail.is_empty() { "7-Zip reported a failure".into() } else { detail })
}

/// What the single member of a stream format is called: the archive's own
/// name without its last extension, which is the name 7-Zip writes when it
/// extracts one. `sample.tar.bz2` holds `sample.tar`; `notes.xz` holds
/// `notes`.
fn stream_member(task: &ArchiveTask) -> String {
    let file = task.first().file_name().unwrap_or_default().to_string_lossy().into_owned();
    match file.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem.to_string(),
        _ => file,
    }
}

/// The one `.tar` a single-stream archive left behind, if that is what it
/// left behind.
/// Everything under `root`, in bytes and files (links not followed). `each`
/// hears the count so far at every file; its error ends the count.
fn count<E>(root: &Path, mut each: impl FnMut(u64, usize) -> Result<(), E>) -> Result<(u64, usize), E> {
    let (mut bytes, mut files) = (0u64, 0usize);
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else { continue };
        for e in read.flatten() {
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                stack.push(e.path());
            } else if t.is_file() {
                // Asked of the file itself: the folder's list, which is what
                // the entry knows, is behind on Windows while the file is
                // still being written.
                bytes = bytes.saturating_add(std::fs::symlink_metadata(e.path()).map_or(0, |m| m.len()));
                files += 1;
                each(bytes, files)?;
            }
        }
    }
    Ok((bytes, files))
}

/// What an extraction wrote, held to the limits it was checked against.
/// `beside` of it is not what the archive's `compressed` bytes expanded to.
fn held_to_limits(root: &Path, limits: &Limits, compressed: u64, beside: u64) -> Result<(), ArchiveError> {
    count(root, |bytes, files| limits.bounds(bytes, files, bytes.saturating_sub(beside), compressed)).map(|_| ())
}

fn lone_tar(destination: &Path) -> Option<PathBuf> {
    let mut found = None;
    for entry in std::fs::read_dir(destination).ok()?.flatten() {
        if found.is_some() {
            return None;
        }
        let path = entry.path();
        if !path.is_file() {
            return None;
        }
        found = Some(path);
    }
    let path = found?;
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    name.ends_with(".tar").then_some(path)
}

/// Where 7-Zip might be: the first place that has one that may be run (on
/// Linux the file a system link ends at). Never `PATH`; see the module docs.
pub fn locate() -> Option<PathBuf> {
    candidates().into_iter().find_map(|p| checked(&p).ok())
}

/// The file to run for `candidate`, or why not: `Err(None)` when there is
/// nothing there, `Err(Some(why))` when what is there may not be run.
fn checked(candidate: &Path) -> Result<PathBuf, Option<String>> {
    #[cfg(target_os = "linux")]
    if SYSTEM_PATHS.iter().any(|s| Path::new(s) == candidate) {
        return system::trusted(candidate, &system::lstat, &|p: &Path| std::fs::read_link(p));
    }
    if is_plain_file(candidate) {
        Ok(candidate.to_path_buf())
    } else {
        Err(None)
    }
}

fn candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    // A development build only: QA points this at a particular copy. A
    // release build ignores it, so nothing on the machine can redirect the
    // executable VoltGet runs.
    if cfg!(debug_assertions) {
        if let Some(set) = std::env::var_os("VOLTGET_SEVENZIP") {
            let path = PathBuf::from(set);
            if path.is_absolute() {
                out.push(path);
            }
        }
    }
    // Beside VoltGet itself: the copy an installer places.
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        #[cfg(not(target_os = "linux"))]
        out.push(dir.join("7-Zip").join("7z.exe"));
        #[cfg(target_os = "linux")]
        {
            out.push(dir.join("7-Zip").join("7zz"));
            out.push(dir.join("7-Zip").join("7z"));
        }
    }
    out.extend(registry_paths());
    #[cfg(not(target_os = "linux"))]
    for var in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        if let Some(dir) = std::env::var_os(var) {
            out.push(PathBuf::from(dir).join("7-Zip").join("7z.exe"));
        }
    }
    // The distributions' own places, each checked before it is run.
    #[cfg(target_os = "linux")]
    out.extend(SYSTEM_PATHS.iter().map(PathBuf::from));
    out.dedup();
    out
}

/// Linux: whether a system path may be run, read through injectable
/// metadata so the rule is tested without a root-owned file.
#[cfg(target_os = "linux")]
mod system {
    use std::io;
    use std::path::{Component, Path, PathBuf};

    /// What the rule needs to know about one path, not following a link.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Meta {
        pub kind: Kind,
        pub uid: u32,
        pub mode: u32,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Kind {
        File,
        Dir,
        Link,
        Other,
    }

    /// The most links followed from one system path.
    const MAX_LINKS: usize = 8;

    /// The machine's answer for `path`, without following a link.
    pub(super) fn lstat(path: &Path) -> io::Result<Meta> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path)?;
        let t = m.file_type();
        let kind = if t.is_symlink() {
            Kind::Link
        } else if t.is_dir() {
            Kind::Dir
        } else if t.is_file() {
            Kind::File
        } else {
            Kind::Other
        };
        Ok(Meta { kind, uid: m.uid(), mode: m.mode() })
    }

    /// Owned by root, and nobody else may write it.
    fn root_only(m: &Meta) -> bool {
        m.uid == 0 && m.mode & 0o022 == 0
    }

    /// Every folder above `path` is a real folder (not a link), owned by
    /// root and writable by nobody else.
    fn folders_above(path: &Path, lstat: &dyn Fn(&Path) -> io::Result<Meta>) -> Result<(), String> {
        for folder in path.ancestors().skip(1) {
            match lstat(folder) {
                Ok(m) if m.kind == Kind::Dir && root_only(&m) => {}
                _ => return Err(format!("{} is not used: {} may be changed by someone other than root", path.display(), folder.display())),
            }
        }
        Ok(())
    }

    /// `path` with `.` and `..` worked out by name. Sound here because every
    /// folder above it has been checked not to be a link.
    fn tidy(path: &Path) -> PathBuf {
        let mut out = PathBuf::new();
        for c in path.components() {
            match c {
                Component::ParentDir => {
                    out.pop();
                }
                Component::CurDir => {}
                other => out.push(other.as_os_str()),
            }
        }
        out
    }

    /// The file to run for the system path `path`: `path` itself, or the
    /// file its links end at, when that file and every folder above each
    /// step are root's alone. `Err(None)`: nothing is there.
    pub(super) fn trusted(
        path: &Path,
        lstat: &dyn Fn(&Path) -> io::Result<Meta>,
        read_link: &dyn Fn(&Path) -> io::Result<PathBuf>,
    ) -> Result<PathBuf, Option<String>> {
        let mut current = path.to_path_buf();
        for _ in 0..=MAX_LINKS {
            if !current.is_absolute() {
                return Err(Some(format!("{} is not used: it leads to a relative path", path.display())));
            }
            let meta = match lstat(&current) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound && current.as_path() == path => return Err(None),
                Err(_) => return Err(Some(format!("{} is not used: it leads to something that cannot be read", path.display()))),
            };
            // Whoever can write a folder on the way can replace what is in it.
            folders_above(&current, lstat).map_err(Some)?;
            match meta.kind {
                Kind::File if root_only(&meta) => return Ok(current),
                Kind::File => {
                    return Err(Some(format!("{} is not used: it is not owned by root, or others may change it", current.display())))
                }
                Kind::Link => {
                    let target = read_link(&current).map_err(|_| Some(format!("{} is not used: its link cannot be read", path.display())))?;
                    let joined = if target.is_absolute() { target } else { current.parent().unwrap_or(Path::new("/")).join(target) };
                    current = tidy(&joined);
                }
                Kind::Dir | Kind::Other => return Err(Some(format!("{} is not used: it is not a file", path.display()))),
            }
        }
        Err(Some(format!("{} is not used: it is a chain of too many links", path.display())))
    }
}

/// An absolute path to a real file — not a directory, and not a symlink or
/// reparse point pointing at one.
fn is_plain_file(path: &Path) -> bool {
    path.is_absolute() && std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

#[cfg(windows)]
fn registry_paths() -> Vec<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6432KEY, RRF_SUBKEY_WOW6464KEY,
    };

    let wide = |s: &str| -> Vec<u16> { std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect() };
    let key = wide("SOFTWARE\\7-Zip");
    let value = wide("Path");
    let mut out = Vec::new();
    for (root, view) in [
        (HKEY_LOCAL_MACHINE, RRF_SUBKEY_WOW6464KEY),
        (HKEY_LOCAL_MACHINE, RRF_SUBKEY_WOW6432KEY),
        (HKEY_CURRENT_USER, 0),
    ] {
        let mut buf = [0u16; 512];
        let mut size = (buf.len() * 2) as u32;
        // SAFETY: a null-terminated key and value name in, an owned buffer
        // and its size out. The call writes at most `size` bytes.
        let status = unsafe {
            RegGetValueW(
                root,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ | view,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                &mut size,
            )
        };
        if status != ERROR_SUCCESS {
            continue;
        }
        let chars = (size as usize / 2).saturating_sub(1).min(buf.len());
        let dir = std::ffi::OsString::from_wide(&buf[..chars]);
        let dir = PathBuf::from(dir);
        if dir.is_absolute() {
            out.push(dir.join("7z.exe"));
        }
    }
    out
}

#[cfg(not(windows))]
fn registry_paths() -> Vec<PathBuf> {
    Vec::new()
}

/// Run the candidate and read its banner. The version it reports is the only
/// thing that decides whether it may be used.
async fn verify(path: &Path, scratch: &Path) -> Result<String, String> {
    if !is_plain_file(path) {
        return Err(format!("{} is not a file", path.display()));
    }
    let opts = RunOptions {
        max_stdout: 64 * 1024,
        ..RunOptions::new(scratch.join("version-check"), Duration::from_secs(60), Arc::new(AtomicBool::new(false)))
    };
    // No command at all: 7-Zip prints its banner and usage, and exits
    // non-zero for want of a command. The banner is what is wanted.
    let out = process::run(path, &[], &opts).await.map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let version = banner_version(&text).ok_or_else(|| format!("{} did not report itself as 7-Zip", path.display()))?;
    let parsed = parse_version(&version).ok_or_else(|| format!("7-Zip reported an unreadable version ({version})"))?;
    let floor = min_version();
    if parsed < floor {
        return Err(format!("7-Zip {version} is older than the {}.{:02} VoltGet needs", floor.0, floor.1));
    }
    Ok(version)
}

/// `7-Zip 22.01 (x86) : Copyright…` → `22.01`. Also matches the `7-Zip (a)`
/// and `7-Zip (z)` reduced builds' banners.
fn banner_version(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| l.starts_with("7-Zip"))
        .find_map(|l| {
            l.split_whitespace()
                .skip(1)
                .find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()))
                .map(str::to_string)
        })
}

fn parse_version(v: &str) -> Option<(u32, u32)> {
    let mut parts = v.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().and_then(|m| m.trim_end_matches(|c: char| !c.is_ascii_digit()).parse().ok()).unwrap_or(0);
    Some((major, minor))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_is_the_newest_percentage_in_the_chunk() {
        // Exactly what 7-Zip writes, with its in-place rewriting.
        assert_eq!(last_percent("\r  0%\r    \r- z1.bin\r"), Some(0));
        assert_eq!(last_percent("\r 52% 2 - z4.bin\r      \r"), Some(520));
        assert_eq!(last_percent("\r 27% 1\r 52% 2\r 76% 3\r"), Some(760), "the newest wins");
        assert_eq!(last_percent("Everything is Ok\r\n"), None);
        assert_eq!(last_percent(""), None);
        assert_eq!(last_percent("\r100%\r"), Some(1000));
        // Nothing here is a percentage, however much it looks like one.
        assert_eq!(last_percent("\rSize:       120000000\r"), None);
        assert_eq!(last_percent("\r50 % spaced\r"), None);
    }

    #[test]
    fn a_listing_becomes_entries() {
        let text = "\r\n7-Zip 22.01 (x86) : Copyright (c) 1999-2022 Igor Pavlov\r\n\r\n\
                    Listing archive: plain.zip\r\n\r\n--\r\nPath = plain.zip\r\nType = zip\r\n\
                    Physical Size = 200535\r\n\r\n----------\r\n\
                    Path = a.txt\r\nFolder = -\r\nSize = 12\r\nEncrypted = -\r\nAttributes = A\r\n\r\n\
                    Path = sub\r\nFolder = +\r\nSize = 0\r\nEncrypted = -\r\nAttributes = D\r\n\r\n\
                    Path = sub\\c.txt\r\nFolder = -\r\nSize = 7\r\nEncrypted = +\r\nAttributes = A\r\n";
        let info = parse_listing(text).unwrap();
        assert_eq!(info.entries.len(), 3);
        assert_eq!(info.entries[0].path, "a.txt");
        assert_eq!(info.entries[0].size, 12);
        assert!(!info.entries[0].is_dir);
        assert!(info.entries[1].is_dir);
        assert_eq!(info.entries[2].path, "sub\\c.txt");
        assert!(info.entries[2].encrypted);
        assert!(info.encrypted());
        assert_eq!(info.total_bytes(), 19);
        assert_eq!(info.file_count(), 2);
        // The archive's own block is not an entry.
        assert!(!info.entries.iter().any(|e| e.path == "plain.zip"));
    }

    #[test]
    fn a_link_entry_is_seen_in_either_notation() {
        // A tar made on Unix: a mode string and a target.
        let unix = "----------\r\nPath = escape\r\nFolder = -\r\nMode = lrw-r--r--\r\n\
                    Symbolic Link = ../../../Windows\r\n\r\n\
                    Path = real.txt\r\nFolder = -\r\nMode = -rw-r--r--\r\nSymbolic Link = \r\n";
        let info = parse_listing(unix).unwrap();
        assert!(info.entries[0].is_link, "a symlink target makes it a link");
        assert!(!info.entries[1].is_link);

        // A Windows-side archive: the reparse bit in the attribute word.
        let win = "----------\r\nPath = junction\r\nFolder = -\r\nAttributes = A RP  00000420\r\n";
        assert!(parse_listing(win).unwrap().entries[0].is_link);
    }

    #[test]
    fn a_stream_archive_whose_member_has_no_name_still_has_one() {
        // Exactly what 22.01 prints for a bzip2: a block, a blank size, and
        // no `Path` anywhere. This used to parse as no entries at all, which
        // `inspect` then reported as `NotAnArchive`.
        let bz2 = "----------\r\nSize = \r\nPacked Size = \r\n";
        let info = parse_listing(bz2).unwrap();
        assert_eq!(info.entries.len(), 1, "the block is an entry even unnamed");
        assert_eq!(info.entries[0].path, "", "and the parser does not invent a name");

        // xz prints the size but still no name.
        let xz = "----------\r\nSize = 10240\r\nPacked Size = 496\r\n";
        assert_eq!(parse_listing(xz).unwrap().entries[0].size, 10240);

        // The name comes from the archive, and matches what 7-Zip writes.
        let t = ArchiveTask {
            format: crate::ArchiveFormat::Bzip2,
            volumes: vec![PathBuf::from("C:/dl/Season 1.tar.bz2")],
            stem: "Season 1".into(),
        };
        assert_eq!(stream_member(&t), "Season 1.tar");
        let bare = ArchiveTask { volumes: vec![PathBuf::from("C:/dl/notes.xz")], ..t.clone() };
        assert_eq!(stream_member(&bare), "notes");
    }

    #[test]
    fn a_hard_link_is_a_link_too() {
        // What 22.01 prints for a tar holding type `1` entries. Note the
        // mode string: an ordinary `-rw-r--r--`, and the size is zero, so
        // the only thing that gives a hard link away is its own field.
        let text = "----------\r\n                    Path = real.txt\r\nFolder = -\r\nSize = 13\r\nMode = -rw-r--r--\r\n                    Symbolic Link = \r\nHard Link = \r\n\r\n                    Path = copy.txt\r\nFolder = -\r\nSize = 0\r\nMode = -rw-r--r--\r\n                    Symbolic Link = \r\nHard Link = real.txt\r\n\r\n                    Path = escape.txt\r\nFolder = -\r\nSize = 0\r\nMode = -rw-r--r--\r\n                    Symbolic Link = \r\nHard Link = ../../../../Windows/win.ini\r\n";
        let info = parse_listing(text).unwrap();
        assert_eq!(info.entries.len(), 3);
        assert!(!info.entries[0].is_link, "an empty field is not a link");
        assert!(info.entries[1].is_link, "a hard link inside the tree is still a link");
        assert!(info.entries[2].is_link);
        assert!(matches!(crate::safety::vet(&info), Err(ArchiveError::UnsafeEntry(_))));
    }

    #[test]
    fn a_missing_volume_is_read_out_of_the_header() {
        let text = "--\r\nPath = multi.part1.rar\r\nType = Rar5\r\n\
                    ERROR = Missing volume : multi.part3.rar\r\nVolumes = 2\r\n\r\n----------\r\n\
                    Path = src\\a.txt\r\nFolder = -\r\nSize = 12\r\n";
        let info = parse_listing(text).unwrap();
        assert_eq!(info.missing_volume.as_deref(), Some("multi.part3.rar"));
        assert_eq!(info.volumes, Some(2));
    }

    #[test]
    fn seven_zips_diagnostics_become_voltgets_errors() {
        // Every one of these was produced by running 7-Zip 22.01.
        assert_eq!(
            classify_output("ERROR: locked.7z : Cannot open encrypted archive. Wrong password?", "", false),
            ArchiveError::PasswordRequired
        );
        assert_eq!(
            classify_output("ERROR: Data Error in encrypted file. Wrong password? : a.txt", "", true),
            ArchiveError::WrongPassword
        );
        assert_eq!(classify_output("ERROR: CRC Failed : b.bin", "", false), ArchiveError::Corrupt);
        assert_eq!(classify_output("ERRORS:\nUnexpected end of archive", "", false), ArchiveError::Corrupt);
        assert_eq!(classify_output("Is not archive\nCan't open as archive: 1", "", false), ArchiveError::NotAnArchive);
        assert_eq!(
            classify_output("ERRORS:\nMissing volume : multi.part3.rar\n", "", false),
            ArchiveError::MissingVolume("multi.part3.rar".into())
        );
        assert_eq!(classify_output("ERROR: Access is denied. : out\\x", "", false), ArchiveError::AccessDenied);
        // Not produced here: Linux's own words for a full disk.
        assert!(matches!(classify_output("", "ERROR: No space left on device : out/x", false), ArchiveError::NotEnoughSpace { .. }));
        // Anything unfamiliar keeps its own line rather than becoming a
        // guess at one of the above.
        assert_eq!(
            classify_output("ERROR: something entirely new", "", false),
            ArchiveError::Engine("ERROR: something entirely new".into())
        );
    }

    /// A-11: what is still being written is counted as it is on the disk now.
    /// Windows' list of the folder says 0 until the file is closed.
    #[test]
    fn a_file_still_being_written_counts_in_full_and_a_count_can_be_ended() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("voltget-archive-count-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let mut open = std::fs::File::create(dir.join("sub").join("open.bin")).unwrap();
        open.write_all(&[0u8; 300_000]).unwrap();
        assert_eq!(count(&dir, |_, _| Ok::<(), ()>(())), Ok((300_000, 1)));
        std::fs::write(dir.join("two.bin"), [0u8; 5]).unwrap();
        assert_eq!(count(&dir, |_, files| if files < 2 { Ok(()) } else { Err(files) }), Err(2));
        drop(open);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_successful_run_reports_what_it_wrote() {
        let text = "Everything is Ok\r\n\r\nFolders: 1\r\nFiles: 3\r\nSize:       200019\r\nCompressed: 200268\r\n";
        assert_eq!(summary(text), ExtractionResult { files: 3, bytes: 200019 });
    }

    #[test]
    fn the_banner_decides_whether_a_binary_may_be_used() {
        assert_eq!(
            banner_version("\r\n7-Zip 22.01 (x86) : Copyright (c) 1999-2022 Igor Pavlov : 2022-07-15\r\n").as_deref(),
            Some("22.01")
        );
        assert_eq!(banner_version("7-Zip (a) 16.02 : Copyright (c) 1999-2016").as_deref(), Some("16.02"));
        assert_eq!(banner_version("7-Zip 25.00 (x64)").as_deref(), Some("25.00"));
        assert_eq!(banner_version("some other program 1.0"), None);

        assert_eq!(parse_version("22.01"), Some((22, 1)));
        assert_eq!(parse_version("9.20"), Some((9, 20)));
        assert!(parse_version("9.20").unwrap() < MIN_VERSION, "9.20 has none of the switches");
        assert!(parse_version("16.02").unwrap() >= MIN_VERSION);
        assert!(parse_version("25.00").unwrap() >= MIN_VERSION);
    }

    #[test]
    fn the_search_never_asks_path() {
        // What it does ask is a fixed list of absolute locations. A relative
        // one would be resolved against the current directory, which is how
        // a `PATH`-style hijack gets in by another door.
        for candidate in candidates() {
            assert!(candidate.is_absolute(), "{} is not absolute", candidate.display());
            assert!(
                candidate.file_name().is_some_and(is_console_name),
                "{} is not a 7-Zip console program's name",
                candidate.display()
            );
        }
        #[cfg(target_os = "linux")]
        {
            // The copy beside VoltGet (7zz, then 7z), then the fixed paths in order.
            let all = candidates();
            let n = all.len();
            assert!(n >= SYSTEM_PATHS.len() + 2, "{all:?}");
            let fixed: Vec<PathBuf> = SYSTEM_PATHS.iter().map(PathBuf::from).collect();
            assert_eq!(&all[n - SYSTEM_PATHS.len()..], fixed.as_slice());
            assert!(all[n - 7].ends_with("7-Zip/7zz") && all[n - 6].ends_with("7-Zip/7z"), "{all:?}");
        }
    }

    #[test]
    fn the_names_a_user_may_choose_are_the_console_programs() {
        use std::ffi::OsStr;
        if cfg!(target_os = "linux") {
            assert!(is_console_name(OsStr::new("7zz")) && is_console_name(OsStr::new("7z")));
            for refused in ["7z.exe", "7za", "7zr", "7Z", "sh", "7z.sh"] {
                assert!(!is_console_name(OsStr::new(refused)), "{refused}");
            }
            assert_eq!(min_version(), MIN_VERSION_LINUX);
            assert!(parse_version("16.02").unwrap() < min_version(), "p7zip 16.02 is not enough on Linux");
            assert!(parse_version("21.07").unwrap() >= min_version() && parse_version("23.01").unwrap() >= min_version());
            // p7zip's banner still reads, so the refusal can name its version.
            assert_eq!(
                banner_version("7-Zip [64] 16.02 : Copyright (c) 1999-2016 Igor Pavlov : 2016-05-21\np7zip Version 16.02").as_deref(),
                Some("16.02")
            );
            assert_eq!(banner_version("7-Zip (z) 22.01 (x64) : Copyright (c) 1999-2022 Igor Pavlov : 2022-07-15").as_deref(), Some("22.01"));
        } else {
            assert!(is_console_name(OsStr::new("7z.exe")) && is_console_name(OsStr::new("7Z.EXE")));
            assert!(!is_console_name(OsStr::new("7zz")) && !is_console_name(OsStr::new("7za.exe")));
            assert_eq!(min_version(), MIN_VERSION);
        }
    }

    /// Linux: a system path is run only when root alone can change it and
    /// every folder above it, and a link there only to such a file.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_system_path_is_run_only_when_root_alone_can_change_it() {
        use std::collections::HashMap;
        use super::system::{trusted, Kind, Meta};

        let root_dir = Meta { kind: Kind::Dir, uid: 0, mode: 0o040755 };
        let root_file = Meta { kind: Kind::File, uid: 0, mode: 0o100755 };
        let link = Meta { kind: Kind::Link, uid: 0, mode: 0o120777 };
        let base = || -> HashMap<PathBuf, Meta> {
            ["/", "/usr", "/usr/bin", "/usr/lib", "/usr/lib/7zip", "/etc", "/etc/alternatives"]
                .into_iter()
                .map(|d| (PathBuf::from(d), root_dir))
                .collect()
        };
        let check = |fs: &HashMap<PathBuf, Meta>, links: &HashMap<PathBuf, PathBuf>, p: &str| {
            let lstat = |q: &Path| fs.get(q).copied().ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound));
            let read_link = |q: &Path| links.get(q).cloned().ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput));
            trusted(Path::new(p), &lstat, &read_link)
        };
        let no_links = HashMap::new();

        // A root-owned file in root-owned folders: run as it is.
        let mut fs = base();
        fs.insert("/usr/bin/7zz".into(), root_file);
        assert_eq!(check(&fs, &no_links, "/usr/bin/7zz"), Ok(PathBuf::from("/usr/bin/7zz")));
        // Nothing there: not a refusal, just nothing.
        assert_eq!(check(&fs, &no_links, "/usr/lib/7zip/7zz"), Err(None));

        // Owned by a user, or writable by group or others: refused.
        for bad in [Meta { uid: 1000, ..root_file }, Meta { mode: 0o100775, ..root_file }, Meta { mode: 0o100757, ..root_file }] {
            let mut fs = base();
            fs.insert("/usr/bin/7zz".into(), bad);
            assert!(matches!(check(&fs, &no_links, "/usr/bin/7zz"), Err(Some(_))), "{bad:?}");
        }
        // A folder on the way that someone else can write: refused.
        let mut fs = base();
        fs.insert("/usr/bin/7zz".into(), root_file);
        fs.insert("/usr/bin".into(), Meta { mode: 0o040777, ..root_dir });
        assert!(matches!(check(&fs, &no_links, "/usr/bin/7zz"), Err(Some(_))));
        let mut fs = base();
        fs.insert("/usr/bin/7zz".into(), root_file);
        fs.insert("/usr".into(), Meta { uid: 1000, ..root_dir });
        assert!(matches!(check(&fs, &no_links, "/usr/bin/7zz"), Err(Some(_))));

        // Debian's alternatives: /usr/bin/7z -> /etc/alternatives/7z ->
        // ../../usr/lib/7zip/7z. Followed, and the file it ends at is run.
        let mut fs = base();
        fs.insert("/usr/bin/7z".into(), link);
        fs.insert("/etc/alternatives/7z".into(), link);
        fs.insert("/usr/lib/7zip/7z".into(), root_file);
        let links: HashMap<PathBuf, PathBuf> = [
            (PathBuf::from("/usr/bin/7z"), PathBuf::from("/etc/alternatives/7z")),
            (PathBuf::from("/etc/alternatives/7z"), PathBuf::from("../../usr/lib/7zip/7z")),
        ]
        .into_iter()
        .collect();
        assert_eq!(check(&fs, &links, "/usr/bin/7z"), Ok(PathBuf::from("/usr/lib/7zip/7z")));
        // ... but not to a file a user owns, nor to one in a folder a user owns.
        let mut user_target = fs.clone();
        user_target.insert("/usr/lib/7zip/7z".into(), Meta { uid: 1000, ..root_file });
        assert!(matches!(check(&user_target, &links, "/usr/bin/7z"), Err(Some(_))));
        let mut home = fs.clone();
        home.insert("/home".into(), root_dir);
        home.insert("/home/me".into(), Meta { uid: 1000, ..root_dir });
        home.insert("/home/me/7z".into(), root_file);
        let to_home: HashMap<PathBuf, PathBuf> = [(PathBuf::from("/usr/bin/7z"), PathBuf::from("/home/me/7z"))].into_iter().collect();
        assert!(matches!(check(&home, &to_home, "/usr/bin/7z"), Err(Some(_))));
        // A loop of links ends, refused.
        let mut looping = base();
        looping.insert("/usr/bin/7z".into(), link);
        let round: HashMap<PathBuf, PathBuf> = [(PathBuf::from("/usr/bin/7z"), PathBuf::from("/usr/bin/7z"))].into_iter().collect();
        assert!(matches!(check(&looping, &round, "/usr/bin/7z"), Err(Some(_))));
        // A folder where the program should be: refused.
        let mut dir = base();
        dir.insert("/usr/bin/7zz".into(), root_dir);
        assert!(matches!(check(&dir, &no_links, "/usr/bin/7zz"), Err(Some(_))));
    }

    /// A copy beside VoltGet or one the user chose is a plain file: a link
    /// there is refused, wherever it points.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_link_the_user_chose_is_refused() {
        let dir = std::env::temp_dir().join(format!("voltget-7z-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real-7zz");
        std::fs::write(&real, b"#!/bin/sh\n").unwrap();
        let chosen = dir.join("7zz");
        std::os::unix::fs::symlink(&real, &chosen).unwrap();
        assert_eq!(checked(&chosen), Err(None), "a link is not a plain file");
        assert_eq!(checked(&real), Ok(real.clone()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_password_goes_in_on_stdin_never_as_an_argument_and_is_never_printed() {
        // Nothing on the command line starts with -p: any process can read
        // a command line.
        assert!(common_switches().iter().all(|a| !a.to_string_lossy().starts_with("-p")));
        // The password is one line on stdin; with none, an empty line, so a
        // 7-Zip that wants one fails rather than waits.
        assert!(password_line(Some("hunter2")).is_ok());
        assert!(password_line(None).is_ok());
        assert!(!format!("{:?}", password_line(Some("hunter2")).unwrap()).contains("hunter2"));
        // A line break cannot be sent as part of one line.
        assert_eq!(password_line(Some("two\nlines")).unwrap_err(), ArchiveError::WrongPassword);

        // Nothing that formats a request can reach the password.
        let task = ArchiveTask { format: crate::ArchiveFormat::Zip, volumes: vec![PathBuf::from("a.zip")], stem: "a".into() };
        let req = ExtractionRequest {
            task: &task,
            destination: Path::new("out"),
            password: Some("hunter2"),
            conflict: ConflictPolicy::Rename,
            cancel: Arc::new(AtomicBool::new(false)),
            limits: crate::limits::Limits::default(),
        };
        assert!(!format!("{req:?}").contains("hunter2"));
    }
}
