// SPDX-License-Identifier: AGPL-3.0-only
//! An install as a transaction.
//!
//! Every operation is written to the journal *before* it changes anything,
//! with what it replaces: a file's previous version is renamed to a backup
//! (never overwritten in place), a registry key's previous values and a
//! shortcut's previous bytes are recorded. Failure or cancel undoes the
//! journal in reverse; commit drops the backups. The journal is on disk, so
//! an install interrupted by a crash or power loss is undone by the next run.
//!
//! **A journal is never an instruction file.** It is only acted on when it
//! is trusted — for a machine install, owned by and writable only by SYSTEM
//! and Administrators — and every entry is checked against what this install
//! could have done: paths inside the validated folder, the scope's two
//! shortcut files, the fixed registry keys of the side that wrote it. A
//! journal that fails either check is not executed.
//!
//! Progress is real: units are the plan's (bytes for files, a fixed weight
//! per system operation), counted as the work is done, and a stage is
//! reported done only when its last operation has been applied.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use voltget_browser::origin::Allowlist;
use voltget_browser::registration::TargetBrowser;
use voltget_browser::HOST_NAME;

use crate::payload::Payload;
use crate::plan::{self, InstallRequest, Op, Side, Step};
use crate::scope::{is_within, same_path, FolderProblem, Places, Scope};
use crate::sys::{self, Registry, System};
use crate::{names, Hive, RegValue, Stage};

pub const JOURNAL_FORMAT: u32 = 1;

/// Browsers VoltGet sets up by itself (`browser.rs` verified()).
pub const VERIFIED_BROWSERS: [TargetBrowser; 4] = [TargetBrowser::Chrome, TargetBrowser::Edge, TargetBrowser::Brave, TargetBrowser::Firefox];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "undo", rename_all = "snake_case")]
pub enum Undo {
    CreatedDir { path: PathBuf },
    Dacl { path: PathBuf, prior: Option<String> },
    Placed { target: PathBuf, backup: Option<PathBuf> },
    Values { hive: Hive, key: String, existed: bool, prior: Vec<(String, RegValue)>, replaced: bool, names: Vec<String> },
    Shortcut { path: PathBuf, prior: Option<String> },
    /// HKCU browser keys (full paths) and manifest files, as they were.
    Browser { keys: Vec<(String, Option<String>)>, manifests: Vec<(PathBuf, Option<String>)> },
    Record { path: PathBuf, prior: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    pub format: u32,
    pub scope: Scope,
    pub side: Side,
    pub dir: PathBuf,
    pub version: String,
    pub entries: Vec<Undo>,
}

/// How an install failed. `message` is for the user; it never carries a
/// secret (there are none in an install).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ErrorKind {
    Cancelled,
    Folder { problem: FolderProblem },
    DiskSpace { needed: u64, free: u64 },
    Payload,
    AccessDenied,
    InUse,
    Registry,
    Shortcut,
    Verify,
    Io,
    /// The folder or its contents redirect elsewhere.
    Unsafe,
    /// A journal could not be trusted or acted on.
    Journal,
    Elevation,
    Conflict,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallError {
    pub kind: ErrorKind,
    pub stage: Option<Stage>,
    pub message: String,
}

impl InstallError {
    pub fn new(kind: ErrorKind, stage: Option<Stage>, message: impl Into<String>) -> InstallError {
        InstallError { kind, stage, message: message.into() }
    }
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// An optional integration that did not take; the install still succeeded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Warning {
    pub stage: Stage,
    pub message: String,
}

/// What the transaction reports as it works.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    StageStarted { stage: Stage },
    StageDone { stage: Stage },
    /// Units done of units planned, for this side.
    Units { done: u64, total: u64 },
}

fn io_kind(e: &std::io::Error) -> ErrorKind {
    match e.raw_os_error() {
        Some(5) => ErrorKind::AccessDenied,
        Some(32) | Some(33) => ErrorKind::InUse,
        Some(112) | Some(39) => ErrorKind::DiskSpace { needed: 0, free: 0 },
        _ => ErrorKind::Io,
    }
}

fn hexs(b: &[u8]) -> String {
    hex::encode(b)
}

/// The record of what an install placed: the uninstaller's list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub product: String,
    pub version: String,
    pub scope: Scope,
    pub dir: PathBuf,
    pub files: Vec<String>,
    pub shortcuts: Vec<PathBuf>,
}

pub fn work_dir(dir: &Path) -> PathBuf {
    dir.join(names::WORK_DIR)
}

fn install_journal_path(dir: &Path) -> PathBuf {
    work_dir(dir).join(names::JOURNAL)
}

fn me_journal_path(places: &Places) -> PathBuf {
    places.temp.join(format!("voltget-setup-me-{}.json", std::process::id()))
}

/// Which steps an operation's failure may leave undone (a warning) rather
/// than fail the install: integrations VoltGet repairs itself at start, or
/// that the user can redo in one click.
pub fn is_optional(step: &Step, places: &Places, scope: Scope) -> bool {
    match &step.op {
        Op::BrowserHosts => true,
        // The installer language is a first-launch hint (lang.rs): VoltGet
        // starts in Windows' language without it.
        Op::SetValues { key, .. } => key == names::RUN_KEY || key == names::AUMID_KEY || key == names::VOLTGET_KEY,
        Op::Shortcut { lnk } => same_path(lnk, &plan::shortcut_paths(scope, places).1),
        Op::DeleteKey { .. } => true,
        _ => false,
    }
}

pub struct Txn<'a> {
    sys: &'a System,
    payload: &'a Payload<'a>,
    req: InstallRequest,
    side: Option<Side>,
    steps: Vec<Step>,
    journal: Journal,
    journal_path: PathBuf,
    persist_ready: bool,
    done: u64,
    total: u64,
    next_stage: usize,
    pub warnings: Vec<Warning>,
    placed: Vec<String>,
    shortcuts: Vec<PathBuf>,
    over: bool,
    /// An all-users install into a folder that already held VoltGet (an
    /// update, or the browser host an uninstall left), rather than a new or
    /// empty one: what else is in it may stay, if it is Administrators' own.
    adopted: bool,
    /// Where this transaction's backups go, in the work folder: a folder of
    /// its own when an earlier one's backup is still locked there.
    backup: PathBuf,
    /// Open while this install is under way: no other setup undoes it.
    lock: Option<std::fs::File>,
    /// Folders files of an earlier version left, to go when empty.
    emptied: Vec<PathBuf>,
}

/// The file an install holds open in its work folder. Windows deletes it
/// when the process ends, however that ends.
const LOCK: &str = "lock";

fn take_lock(dir: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const DELETE: u32 = 0x0001_0000;
    const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
    std::fs::OpenOptions::new().write(true).create(true).truncate(false).access_mode(GENERIC_WRITE | DELETE).share_mode(0).custom_flags(FILE_FLAG_DELETE_ON_CLOSE).open(work_dir(dir).join(LOCK))
}

/// Refused while another setup installs into `dir`: its journal looks like
/// one a crash left, and undoing it would pull the files from under it (RC4).
fn check_idle(dir: &Path) -> Result<(), InstallError> {
    let lock = work_dir(dir).join(LOCK);
    if std::fs::symlink_metadata(&lock).is_err() && !lock.exists() {
        return Ok(());
    }
    match std::fs::OpenOptions::new().write(true).open(&lock) {
        Err(e) if matches!(e.raw_os_error(), Some(32) | Some(33)) => Err(InstallError::new(ErrorKind::InUse, None, "Another VoltGet Setup is installing into this folder. Let it finish first.")),
        _ => Ok(()),
    }
}

/// After an interrupted install was undone: whether this one may go on, by
/// the rules setup's own check could not apply to what that one had left.
fn still_allowed(sys: &System, payload: &Payload, req: &InstallRequest) -> Result<(), InstallError> {
    use crate::existing::{self, Decision};
    use crate::scope::FolderProbe;
    let refuse = |m: String| Err(InstallError::new(ErrorKind::Conflict, None, m));
    let d = existing::decide(&existing::find(sys), req.scope, &payload.manifest.version);
    if !d.allowed() && !matches!(d, Decision::OtherScope { .. }) {
        return refuse(d.message().unwrap_or_default());
    }
    if let Some(fixed) = d.fixed_dir() {
        if !same_path(fixed, &req.dir) {
            return refuse("VoltGet is already installed in another folder; updates keep that folder.".into());
        }
        return Ok(());
    }
    if !req.dir.is_dir() {
        return Ok(());
    }
    let problem = |p: FolderProblem| InstallError::new(ErrorKind::Folder { problem: p.clone() }, None, p.message());
    let names = sys::fs::DiskProbe.entries(&req.dir).ok_or(FolderProblem::NotEmpty).map_err(problem)?;
    if crate::scope::existing_folder(&names).map_err(problem)? {
        return refuse("That folder holds a VoltGet that is not registered on this PC. Choose another folder.".into());
    }
    Ok(())
}

impl<'a> Txn<'a> {
    /// Prepare an install. `side`: `None` for everything (Just me, in one
    /// process), `Some(Install)` for the helper's half, `Some(Me)` for the
    /// setup's half of an all-users install. Nothing is changed yet, except
    /// that an interrupted earlier install into the same folder is undone.
    pub fn begin(sys: &'a System, payload: &'a Payload<'a>, req: InstallRequest, side: Option<Side>) -> Result<Txn<'a>, InstallError> {
        let steps: Vec<Step> = plan::plan(&payload.manifest, &req, &sys.places).into_iter().filter(|s| side.map(|x| s.side == x).unwrap_or(true)).collect();
        let total = plan::units(&steps, None);
        let installs = side != Some(Side::Me);
        if installs {
            if req.scope == Scope::Machine {
                // SEC-02 on the in-process path too (run 3): an elevated
                // setup (/S /ALLUSERS, /NORELAUNCH) does not go through the
                // UAC helper's `validate_begin`.
                crate::helper::check_ancestors(sys, payload, &req.dir)?;
            }
            let needed = payload.manifest.total_size() + 32 * 1024 * 1024;
            if let Some(free) = sys::fs::free_bytes(&req.dir) {
                if free < needed {
                    return Err(InstallError::new(ErrorKind::DiskSpace { needed, free }, None, format!("VoltGet needs {} MB free on this drive; {} MB are free.", needed / 1_048_576, free / 1_048_576)));
                }
            }
            check_idle(&req.dir)?;
            let interrupted = install_journal_path(&req.dir).is_file();
            recover(sys, &req.dir, req.scope)?;
            if interrupted {
                still_allowed(sys, payload, &req)?;
            }
        }
        let backup = work_dir(&req.dir).join("backup");
        let adopted = installs && req.scope == Scope::Machine && existing_voltget(&req.dir)?;
        let journal_path = if installs { install_journal_path(&req.dir) } else { me_journal_path(&sys.places) };
        if !installs {
            // The temp folder is normally there; a fresh profile (or a
            // sandbox) may not have it yet, and without a journal no step runs.
            if let Some(parent) = journal_path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| InstallError::new(io_kind(&e), None, format!("could not prepare the installation journal: {e}")))?;
            }
        }
        let journal = Journal { format: JOURNAL_FORMAT, scope: req.scope, side: side.unwrap_or(Side::Install), dir: req.dir.clone(), version: payload.manifest.version.clone(), entries: Vec::new() };
        Ok(Txn { sys, payload, req, side, steps, journal, journal_path, persist_ready: !installs, done: 0, total, next_stage: 0, warnings: Vec::new(), placed: Vec::new(), shortcuts: Vec::new(), over: false, adopted, backup, lock: None, emptied: Vec::new() })
    }

    pub fn total_units(&self) -> u64 {
        self.total
    }

    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    /// Run the next stage. Stages run in order, each exactly once.
    pub fn run_stage(&mut self, stage: Stage, cancel: &AtomicBool, ev: &mut dyn FnMut(Event)) -> Result<(), InstallError> {
        if self.over || Stage::ALL.get(self.next_stage) != Some(&stage) {
            return Err(InstallError::new(ErrorKind::Internal, Some(stage), "stages must run in order"));
        }
        self.next_stage += 1;
        ev(Event::StageStarted { stage });
        let steps: Vec<Step> = self.steps.iter().filter(|s| s.stage == stage).cloned().collect();
        for step in steps {
            if cancel.load(Ordering::SeqCst) {
                return Err(InstallError::new(ErrorKind::Cancelled, Some(stage), "Installation was cancelled."));
            }
            match self.apply(&step, ev) {
                Ok(()) => {}
                Err(e) if e.kind != ErrorKind::Cancelled && is_optional(&step, &self.sys.places, self.req.scope) => {
                    self.warnings.push(Warning { stage, message: e.message });
                }
                Err(mut e) => {
                    e.stage = Some(stage);
                    return Err(e);
                }
            }
            self.done += step.units;
            ev(Event::Units { done: self.done.min(self.total), total: self.total });
        }
        ev(Event::StageDone { stage });
        Ok(())
    }

    pub fn run_all(&mut self, cancel: &AtomicBool, ev: &mut dyn FnMut(Event)) -> Result<(), InstallError> {
        for s in Stage::ALL {
            self.run_stage(s, cancel, ev)?;
        }
        Ok(())
    }

    fn persist(&mut self) -> Result<(), InstallError> {
        if !self.persist_ready {
            return Ok(());
        }
        let json = serde_json::to_vec(&self.journal).map_err(|e| InstallError::new(ErrorKind::Internal, None, e.to_string()))?;
        let tmp = self.journal_path.with_extension("tmp");
        std::fs::write(&tmp, json).and_then(|_| std::fs::rename(&tmp, &self.journal_path)).map_err(|e| InstallError::new(io_kind(&e), None, format!("could not write the installation journal: {e}")))?;
        if self.req.scope == Scope::Machine && self.side != Some(Side::Me) && self.sys.protect_dirs {
            // Owned by Administrators: only then is it trusted after a crash.
            sys::acl::set_dacl(&self.journal_path, sys::acl::MACHINE_DIR_SDDL).map_err(|e| InstallError::new(ErrorKind::AccessDenied, None, e))?;
        }
        Ok(())
    }

    fn push(&mut self, u: Undo) -> Result<(), InstallError> {
        self.journal.entries.push(u);
        self.persist()
    }

    fn apply(&mut self, step: &Step, ev: &mut dyn FnMut(Event)) -> Result<(), InstallError> {
        let dir = self.req.dir.clone();
        let err = |kind: ErrorKind, m: String| InstallError::new(kind, Some(step.stage), m);
        match &step.op {
            Op::CreateDir => {
                let mut missing = Vec::new();
                let mut p = Some(dir.as_path());
                while let Some(d) = p {
                    if d.exists() {
                        break;
                    }
                    missing.push(d.to_path_buf());
                    p = d.parent();
                }
                if self.req.scope == Scope::User {
                    std::fs::create_dir_all(&dir).map_err(|e| err(io_kind(&e), format!("could not create {}: {e}", dir.display())))?;
                    for d in missing.iter().rev() {
                        self.journal.entries.push(Undo::CreatedDir { path: d.clone() });
                    }
                    self.make_work_dir(step)?;
                } else {
                    // Before anything is created: no link on the way.
                    sys::fs::check_canonical(&dir).map_err(|m| err(ErrorKind::Unsafe, m))?;
                    // Outside Program Files, each folder setup makes (the
                    // install folder and any above it) is Administrators' own
                    // from its first moment: never, even briefly, with its
                    // drive's permissions, which let any user write in it or
                    // rename it (SEC-02; audit run 3, F4 variant b).
                    let lock = (plan::needs_protection(self.req.scope, &dir, &self.sys.places) && self.sys.protect_dirs).then(|| self.sys.lock());
                    for d in missing.iter().rev() {
                        let made = match &lock {
                            Some(l) => sys::fs::create_dir_locked(d, &l.sddl),
                            None => std::fs::create_dir(d),
                        };
                        made.map_err(|e| match e.kind() {
                            // Someone else made it between the check and now.
                            std::io::ErrorKind::AlreadyExists => err(ErrorKind::Unsafe, format!("{} appeared while setup was creating it", d.display())),
                            _ => err(io_kind(&e), format!("could not create {}: {e}", d.display())),
                        })?;
                        self.journal.entries.push(Undo::CreatedDir { path: d.clone() });
                    }
                }
            }
            Op::SecureDir => {
                let protect = plan::needs_protection(self.req.scope, &dir, &self.sys.places) && self.sys.protect_dirs;
                let lock = self.sys.lock();
                if protect {
                    let prior = sys::acl::dacl(&dir);
                    self.journal.entries.push(Undo::Dacl { path: dir.clone(), prior });
                    sys::acl::set_dacl(&dir, &lock.sddl).map_err(|m| err(ErrorKind::AccessDenied, m))?;
                }
                sys::fs::check_canonical(&dir).map_err(|m| err(ErrorKind::Unsafe, m))?;
                // Looked into again now that only Administrators may change
                // it (audit run 3, F4): what was checked before, by setup or
                // at begin, may have changed since, and a folder that could
                // not be listed then can be now. Through handles that follow
                // no link; an update's folder all the way down.
                let adopted = self.adopted;
                let found = sys::fs::contents(&dir, adopted, &|_| false).map_err(|m| err(if adopted { ErrorKind::Unsafe } else { ErrorKind::Folder { problem: FolderProblem::NotEmpty } }, m))?;
                // Owned by Administrators and writable by no one else, or
                // nothing is installed in it (SEC-02): read through the same
                // handle the folder was listed by.
                if protect && !found.sddl.as_deref().is_some_and(|s| lock.trusted_sddl(s)) {
                    return Err(err(ErrorKind::Unsafe, format!("{} could not be made Administrators' own", dir.display())));
                }
                self.check_entries(step, &found.entries, &|_| false)?;
                self.make_work_dir(step)?;
            }
            Op::VerifyPayload => {
                let mut sent = 0u64;
                let base = self.done;
                for f in &self.payload.manifest.files {
                    self.payload
                        .extract(f, &mut std::io::sink(), &mut |n| {
                            sent += n / 4;
                            ev(Event::Units { done: (base + sent).min(base + step.units), total: self.total });
                        })
                        .map_err(|e| err(ErrorKind::Payload, e.to_string()))?;
                }
            }
            Op::PlaceFile { path } => self.place(step, path, ev)?,
            Op::BrowserHosts => self.browser_hosts().map_err(|m| err(ErrorKind::Registry, m))?,
            Op::SetValues { hive, key, values, replace } => {
                let reg = &self.sys.reg;
                let existed = reg.key_exists(*hive, key);
                let prior = if *replace {
                    reg.values(*hive, key).unwrap_or_default()
                } else {
                    values.iter().filter_map(|(n, _)| reg.get(*hive, key, n).map(|v| (n.clone(), v))).collect()
                };
                let names_set: Vec<String> = values.iter().map(|(n, _)| n.clone()).collect();
                self.push(Undo::Values { hive: *hive, key: key.clone(), existed, prior, replaced: *replace, names: names_set })?;
                if *replace {
                    reg.delete_key(*hive, key).map_err(|m| err(ErrorKind::Registry, m))?;
                }
                for (n, v) in values {
                    reg.set(*hive, key, n, v).map_err(|m| err(ErrorKind::Registry, m))?;
                }
            }
            Op::DeleteKey { hive, key } => {
                let reg = &self.sys.reg;
                if let Some(prior) = reg.values(*hive, key) {
                    self.push(Undo::Values { hive: *hive, key: key.clone(), existed: true, prior, replaced: true, names: Vec::new() })?;
                    reg.delete_key(*hive, key).map_err(|m| err(ErrorKind::Registry, m))?;
                }
            }
            Op::Shortcut { lnk } => {
                if sys::fs::is_reparse_point(lnk) {
                    return Err(err(ErrorKind::Unsafe, format!("{} is a link to another location", lnk.display())));
                }
                let prior = std::fs::read(lnk).ok().map(|b| hexs(&b));
                self.push(Undo::Shortcut { path: lnk.clone(), prior })?;
                let exe = plan::app_exe(&dir);
                let spec = sys::shell::ShortcutSpec { target: exe.clone(), args: String::new(), workdir: dir.clone(), icon: exe, description: "VoltGet".into(), aumid: names::AUMID.into() };
                sys::shell::create_shortcut(lnk, &spec).map_err(|m| err(ErrorKind::Shortcut, m))?;
                self.shortcuts.push(lnk.clone());
            }
            Op::VerifyInstalled => {
                if self.req.scope == Scope::Machine {
                    // Every file and folder in an all-users install is one
                    // this install placed (or, in an update, one already
                    // there and Administrators' own), and each is
                    // Administrators' own by its own owner and DACL (audit
                    // run 3, F4). Before anything is read: no link inside.
                    let mut known = std::collections::HashSet::new();
                    for f in &self.payload.manifest.files {
                        let mut p = Some(Path::new(&f.path));
                        while let Some(q) = p.filter(|q| !q.as_os_str().is_empty()) {
                            known.insert(q.to_string_lossy().replace('/', "\\").to_lowercase());
                            p = q.parent();
                        }
                    }
                    known.insert(names::RECORD.to_lowercase());
                    let work = |r: &Path| same_path(r, Path::new(names::WORK_DIR));
                    let found = sys::fs::contents(&dir, true, &work).map_err(|m| err(ErrorKind::Unsafe, m))?;
                    let entries: Vec<sys::fs::Entry> = found.entries.into_iter().filter(|e| !work(&e.rel) || e.link).collect();
                    self.check_entries(step, &entries, &|r| known.contains(&r.to_string_lossy().to_lowercase()))?;
                }
                let base = self.done;
                let mut sent = 0u64;
                for f in &self.payload.manifest.files {
                    let p = dir.join(f.path.replace('/', "\\"));
                    let data = std::fs::read(&p).map_err(|e| err(io_kind(&e), format!("{} is missing after installation: {e}", f.path)))?;
                    if data.len() as u64 != f.size || hex::encode(Sha256::digest(&data)) != f.sha256 {
                        return Err(err(ErrorKind::Verify, format!("{} does not match the package after installation.", f.path)));
                    }
                    sent += f.size / 4;
                    ev(Event::Units { done: (base + sent).min(base + step.units), total: self.total });
                }
            }
            Op::WriteRecord => {
                let kept = self.retire_old_files(step)?;
                let path = dir.join(names::RECORD);
                let prior = std::fs::read(&path).ok().map(|b| hexs(&b));
                // Shortcuts made by the other side are not ours to list.
                let (start, desktop) = plan::shortcut_paths(self.req.scope, &self.sys.places);
                let mut shortcuts = vec![start];
                if self.req.desktop_shortcut {
                    shortcuts.push(desktop);
                }
                let record = Record {
                    product: "VoltGet".into(),
                    version: self.payload.manifest.version.clone(),
                    scope: self.req.scope,
                    dir: dir.clone(),
                    files: self.payload.manifest.files.iter().map(|f| f.path.clone()).chain(kept).collect(),
                    shortcuts,
                };
                self.push(Undo::Record { path: path.clone(), prior })?;
                let json = serde_json::to_vec_pretty(&record).unwrap();
                let written = match self.locked_files() {
                    // Administrators' own from its first moment, as every
                    // file placed is, then renamed over the earlier one.
                    Some(sddl) => {
                        let staged = work_dir(&dir).join("new").join("record.tmp");
                        let _ = std::fs::remove_file(&staged);
                        sys::fs::create_new_locked(&staged, &sddl).and_then(|mut f| std::io::Write::write_all(&mut f, &json)).and_then(|_| std::fs::rename(&staged, &path))
                    }
                    None => std::fs::write(&path, json),
                };
                written.map_err(|e| err(io_kind(&e), format!("could not write the install record: {e}")))?;
            }
        }
        Ok(())
    }

    /// Files the version being replaced placed and this one no longer has (a
    /// library with a new name): out of the folder, with the backups. They
    /// would stay for good, as the new record would not list them, and after
    /// an uninstall their folder would count as someone else's (RC4). Returns
    /// those that could not be moved, for the new record.
    fn retire_old_files(&mut self, step: &Step) -> Result<Vec<String>, InstallError> {
        let dir = self.req.dir.clone();
        let old = std::fs::read(dir.join(names::RECORD)).ok().and_then(|b| serde_json::from_slice::<Record>(&b).ok());
        let Some(old) = old.filter(|r| same_path(&r.dir, &dir)) else { return Ok(Vec::new()) };
        let mut kept = Vec::new();
        for rel in old.files {
            let target = dir.join(rel.replace('/', "\\"));
            let ours = is_within(&target, &dir) && !same_path(&target, &dir) && !is_within(&target, &work_dir(&dir)) && !same_path(&target, &dir.join(names::RECORD));
            let still = self.payload.manifest.files.iter().any(|f| same_path(&dir.join(f.path.replace('/', "\\")), &target));
            if !ours || still || !std::fs::symlink_metadata(&target).is_ok_and(|m| m.is_file()) || target.parent().is_some_and(sys::fs::is_reparse_point) {
                continue;
            }
            let backup = self.backup.join(rel.replace('/', "\\"));
            if let Some(p) = backup.parent() {
                std::fs::create_dir_all(p).map_err(|e| InstallError::new(io_kind(&e), Some(step.stage), e.to_string()))?;
            }
            self.push(Undo::Placed { target: target.clone(), backup: Some(backup.clone()) })?;
            if std::fs::rename(&target, &backup).is_err() {
                kept.push(rel);
                continue;
            }
            let mut p = target.parent();
            while let Some(d) = p.filter(|d| !same_path(d, &dir)) {
                self.emptied.push(d.to_path_buf());
                p = d.parent();
            }
        }
        Ok(kept)
    }

    /// The transaction's working folder, fresh, and from now on the journal
    /// on disk. Backups a locked file kept behind at the last commit go.
    fn make_work_dir(&mut self, step: &Step) -> Result<(), InstallError> {
        let err = |kind: ErrorKind, m: String| InstallError::new(kind, Some(step.stage), m);
        let work = work_dir(&self.req.dir);
        if work.exists() {
            let _ = std::fs::remove_dir_all(&work);
        }
        // What is still in there is an old program that still runs. Its name
        // is not used again: this install's own file could not be moved onto
        // it, and undoing would take the old one for this one's backup (RC4).
        let mut n = 0;
        while self.backup.exists() {
            n += 1;
            self.backup = work.join("backup").join(format!("again-{n}"));
        }
        for d in [work.clone(), work.join("new"), self.backup.clone()] {
            std::fs::create_dir_all(&d).map_err(|e| err(io_kind(&e), format!("could not create {}: {e}", d.display())))?;
        }
        self.lock = Some(take_lock(&self.req.dir).map_err(|e| err(io_kind(&e), format!("another setup may be installing into this folder: {e}")))?);
        self.journal.entries.push(Undo::CreatedDir { path: work });
        self.persist_ready = true;
        self.persist()
    }

    /// The descriptor every file an all-users install writes into its folder
    /// is created with, when permissions are applied (not in a sandbox).
    fn locked_files(&self) -> Option<String> {
        (self.req.scope == Scope::Machine && self.sys.protect_dirs).then(|| self.sys.lock().file_sddl())
    }

    /// What was found in an all-users install folder (`entries`, below it)
    /// is VoltGet's (audit run 3, F4): no link anywhere; in a new or empty
    /// folder nothing but what this install placed (`known`); and each entry
    /// Administrators' own, by its own owner and DACL: what this install
    /// placed wherever permissions are applied, and, outside Program Files,
    /// whatever an update finds beside VoltGet. A stranger's entry fails the
    /// install, which then rolls back what it did; the entry itself is never
    /// touched (setup never removes what it did not place).
    fn check_entries(&self, step: &Step, entries: &[sys::fs::Entry], known: &dyn Fn(&Path) -> bool) -> Result<(), InstallError> {
        let err = |kind: ErrorKind, m: String| InstallError::new(kind, Some(step.stage), m);
        let dir = &self.req.dir;
        if let Some(e) = entries.iter().find(|e| e.link) {
            return Err(err(ErrorKind::Unsafe, format!("{} is a link to another location", dir.join(&e.rel).display())));
        }
        if !self.adopted {
            if let Some(e) = entries.iter().find(|e| !known(&e.rel)) {
                return Err(err(ErrorKind::Folder { problem: FolderProblem::NotEmpty }, format!("{} was not placed by this installation", dir.join(&e.rel).display())));
            }
        }
        let lock = self.sys.lock();
        let placed_checked = self.sys.protect_dirs;
        let others_checked = plan::needs_protection(self.req.scope, dir, &self.sys.places) && self.sys.protect_dirs;
        for e in entries {
            let check = if known(&e.rel) { placed_checked } else { others_checked };
            if check && !e.sddl.as_deref().is_some_and(|s| lock.trusted_entry_sddl(s)) {
                return Err(err(ErrorKind::Unsafe, format!("{} is not Administrators' own: another user could change it ({})", dir.join(&e.rel).display(), e.sddl.as_deref().unwrap_or("unreadable"))));
            }
        }
        Ok(())
    }

    fn place(&mut self, step: &Step, rel: &str, ev: &mut dyn FnMut(Event)) -> Result<(), InstallError> {
        let err = |kind: ErrorKind, m: String| InstallError::new(kind, Some(step.stage), m);
        let f = self.payload.manifest.file(rel).cloned().ok_or_else(|| err(ErrorKind::Payload, format!("{rel} is not in the package")))?;
        let dir = self.req.dir.clone();
        let target = dir.join(f.path.replace('/', "\\"));
        if !is_within(&target, &dir) {
            return Err(err(ErrorKind::Unsafe, format!("{rel} is outside the install folder")));
        }
        if self.req.scope == Scope::Machine && !self.adopted && self.placed.is_empty() {
            // Nothing but the transaction's own folder before the first file
            // (audit run 3, F4): what is placed never joins a stranger's.
            let found = sys::fs::contents(&dir, false, &|_| false).map_err(|m| err(ErrorKind::Folder { problem: FolderProblem::NotEmpty }, m))?;
            let entries: Vec<sys::fs::Entry> = found.entries.into_iter().filter(|e| !same_path(&e.rel, Path::new(names::WORK_DIR)) || e.link).collect();
            self.check_entries(step, &entries, &|_| false)?;
        }
        let locked = self.locked_files();
        // Parent folders inside the install folder.
        if let Some(parent) = target.parent() {
            let mut missing = Vec::new();
            let mut p = Some(parent);
            while let Some(d) = p {
                if d.exists() || same_path(d, &dir) {
                    break;
                }
                missing.push(d.to_path_buf());
                p = d.parent();
            }
            for d in missing.iter().rev() {
                // All users: Administrators' own from its first moment.
                let made = match &locked {
                    Some(_) => sys::fs::create_dir_locked(d, &self.sys.lock().sddl),
                    None => std::fs::create_dir(d),
                };
                made.map_err(|e| err(io_kind(&e), format!("could not create {}: {e}", d.display())))?;
                self.journal.entries.push(Undo::CreatedDir { path: d.clone() });
            }
            if sys::fs::is_reparse_point(parent) {
                return Err(err(ErrorKind::Unsafe, format!("{} is a link to another location", parent.display())));
            }
        }
        if sys::fs::is_reparse_point(&target) || target.is_dir() {
            return Err(err(ErrorKind::Unsafe, format!("{} is not a plain file", target.display())));
        }
        // Decompress, hash and check into a new staging file.
        let staged = work_dir(&dir).join("new").join(format!("{}.tmp", self.placed.len()));
        // One an earlier install left there (its folder could not go whole).
        let _ = std::fs::remove_file(&staged);
        {
            // All users: the file is Administrators' own by its own owner and
            // DACL from its first moment, whatever the staging folder's
            // permissions; a rename keeps them (audit run 3, F4).
            let created = match &locked {
                Some(sddl) => sys::fs::create_new_locked(&staged, sddl),
                None => std::fs::OpenOptions::new().write(true).create_new(true).open(&staged),
            };
            let mut out = created.map_err(|e| err(io_kind(&e), format!("could not stage {rel}: {e}")))?;
            let base = self.done;
            let total = self.total;
            let mut sent = 0u64;
            self.payload
                .extract(&f, &mut out, &mut |n| {
                    sent += n;
                    ev(Event::Units { done: (base + sent).min(total), total });
                })
                .map_err(|e| {
                    let _ = std::fs::remove_file(&staged);
                    err(ErrorKind::Payload, e.to_string())
                })?;
            out.sync_all().map_err(|e| err(io_kind(&e), format!("could not write {rel}: {e}")))?;
        }
        let backup = target.exists().then(|| self.backup.join(f.path.replace('/', "\\")));
        self.push(Undo::Placed { target: target.clone(), backup: backup.clone() })?;
        if let Some(b) = &backup {
            if let Some(bp) = b.parent() {
                std::fs::create_dir_all(bp).map_err(|e| err(io_kind(&e), e.to_string()))?;
            }
            // A running executable can be renamed: a browser holding the
            // native host open does not block an update.
            std::fs::rename(&target, b).map_err(|e| err(io_kind(&e), format!("{rel} is in use and could not be replaced: {e}")))?;
        }
        std::fs::rename(&staged, &target).map_err(|e| err(io_kind(&e), format!("could not place {rel}: {e}")))?;
        self.placed.push(f.path.clone());
        Ok(())
    }

    fn browser_hosts(&mut self) -> Result<(), String> {
        let r = self.sys.registrar();
        let host = self.req.dir.join(names::HOST_EXE);
        // Snapshot every key and manifest registration can touch.
        let raw = Registry::system();
        let keys: Vec<(String, Option<String>)> = TargetBrowser::ALL
            .iter()
            .map(|b| r.key_path(*b))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(|k| {
                let v = raw.get(Hive::User, &k, "").and_then(|v| if let RegValue::Sz(s) = v { Some(s) } else { None });
                (k, v)
            })
            .collect();
        let manifests: Vec<(PathBuf, Option<String>)> = TargetBrowser::ALL
            .iter()
            .map(|b| {
                let p = self.sys.manifest_dir.join(format!("{HOST_NAME}.{}.json", b.id()));
                let prior = std::fs::read(&p).ok().map(|d| hexs(&d));
                (p, prior)
            })
            .collect();
        self.push(Undo::Browser { keys, manifests }).map_err(|e| e.message)?;
        let allow = Allowlist::builtin();
        if self.sys.app_data.is_dir() {
            // VoltGet ran here before: its settings know which browsers the
            // user removed. Repair only what is registered; the app adds the
            // rest at its next start, honouring the user's choices.
            r.repair(&host, &allow).map_err(|e| format!("browser integration: {e}"))?;
        } else {
            for b in VERIFIED_BROWSERS.into_iter().filter(|b| b.installed()) {
                r.register(b, &host, &allow).map_err(|e| format!("browser integration for {}: {e}", b.id()))?;
            }
        }
        Ok(())
    }

    /// Keep the result: drop backups and the journal. Files a running
    /// program still holds stay in the work folder until the next run.
    pub fn commit(mut self) -> Result<Vec<Warning>, InstallError> {
        if self.next_stage != Stage::ALL.len() {
            return Err(InstallError::new(ErrorKind::Internal, None, "commit before every stage ran"));
        }
        self.over = true;
        if self.side == Some(Side::Me) {
            let _ = std::fs::remove_file(&self.journal_path);
        } else {
            let work = work_dir(&self.req.dir);
            self.emptied.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
            for d in &self.emptied {
                let _ = std::fs::remove_dir(d);
            }
            let _ = std::fs::remove_file(&self.journal_path);
            self.lock = None;
            let _ = std::fs::remove_dir_all(&work);
            if work.exists() {
                // A backup still open (the old native host, in a browser):
                // removed at the next install or uninstall.
                let _ = std::fs::remove_file(work.join(names::JOURNAL));
            }
        }
        Ok(std::mem::take(&mut self.warnings))
    }

    /// Undo everything this transaction did, newest first.
    pub fn rollback(mut self) -> Vec<String> {
        self.over = true;
        self.lock = None;
        let failures = undo_all(self.sys, &self.journal);
        if failures.is_empty() {
            let _ = std::fs::remove_file(&self.journal_path);
            if self.side != Some(Side::Me) {
                let _ = std::fs::remove_dir_all(work_dir(&self.req.dir));
            }
        }
        failures
    }
}

impl Drop for Txn<'_> {
    fn drop(&mut self) {
        // Neither committed nor rolled back (a panic): the journal on disk
        // makes the next run undo it.
    }
}

/// Whether an all-users install's folder already holds VoltGet (an update,
/// or the browser host an uninstall had to leave), rather than nothing. Read
/// again as the install begins, whatever setup's own check found (audit run
/// 3, F4): a folder holding anything else, or one that cannot be listed, is
/// refused before anything is done.
fn existing_voltget(dir: &Path) -> Result<bool, InstallError> {
    let refuse = |m: String| InstallError::new(ErrorKind::Folder { problem: FolderProblem::NotEmpty }, None, m);
    // Not there (or a link, which creating the folder refuses): nothing in it.
    if !dir.is_dir() || sys::fs::is_reparse_point(dir) {
        return Ok(false);
    }
    let found = sys::fs::contents(dir, false, &|_| false).map_err(refuse)?;
    let names: Vec<String> = found.entries.iter().map(|e| e.rel.to_string_lossy().into_owned()).collect();
    match crate::scope::existing_folder(&names) {
        Ok(_) => Ok(!names.is_empty()),
        Err(p) => Err(refuse(format!("{}: {}", dir.display(), p.message()))),
    }
}

fn undo_all(sys: &System, j: &Journal) -> Vec<String> {
    let mut failures = Vec::new();
    let work = work_dir(&j.dir);
    for u in j.entries.iter().rev() {
        // Something is not undone yet: its backup and the journal are in
        // there, and a later run tries again (RC4).
        if !failures.is_empty() && matches!(u, Undo::CreatedDir { path } if path.ends_with(names::WORK_DIR)) {
            continue;
        }
        if let Err(m) = undo(sys, u, &work) {
            failures.push(m);
        }
    }
    failures
}

/// Take a file this install placed out of the way. One that runs already (a
/// browser started the new host) cannot be deleted, but it can be moved: to
/// the work folder, which goes with the next install or uninstall (RC4).
fn take_out(target: &Path, work: &Path) -> Result<(), String> {
    let Err(e) = std::fs::remove_file(target) else { return Ok(()) };
    let aside = (0..1000).map(|n| work.join(format!("aside-{n}"))).find(|p| !p.exists());
    match aside {
        Some(a) if std::fs::rename(target, &a).is_ok() => Ok(()),
        _ => Err(format!("{}: {e}", target.display())),
    }
}

fn undo(sys: &System, u: &Undo, work: &Path) -> Result<(), String> {
    match u {
        Undo::CreatedDir { path } => {
            if path.ends_with(names::WORK_DIR) {
                let _ = std::fs::remove_dir_all(path);
            } else {
                // Only if empty: never a folder someone put files into.
                let _ = std::fs::remove_dir(path);
            }
            Ok(())
        }
        Undo::Dacl { path, prior } => match prior {
            Some(sddl) if path.exists() => sys::acl::set_dacl(path, sddl),
            _ => Ok(()),
        },
        Undo::Placed { target, backup } => {
            if let Some(b) = backup.as_ref().filter(|b| b.exists()) {
                if target.exists() {
                    take_out(target, work)?;
                }
                std::fs::rename(b, target).map_err(|e| format!("{}: {e}", target.display()))
            } else if backup.is_none() && target.exists() {
                take_out(target, work)
            } else {
                Ok(())
            }
        }
        Undo::Values { hive, key, existed, prior, replaced, names } => {
            let reg = &sys.reg;
            if *replaced {
                reg.delete_key(*hive, key)?;
            } else {
                for n in names {
                    reg.delete_value(*hive, key, n)?;
                }
            }
            for (n, v) in prior {
                reg.set(*hive, key, n, v)?;
            }
            if !existed && prior.is_empty() && (*replaced || reg.values(*hive, key).map(|v| v.is_empty()).unwrap_or(false)) {
                // A key this install created, left empty: gone, as before.
                reg.delete_key(*hive, key)?;
            }
            Ok(())
        }
        Undo::Shortcut { path, prior } => match prior {
            Some(h) => std::fs::write(path, hex::decode(h).unwrap_or_default()).map_err(|e| format!("{}: {e}", path.display())),
            None => {
                let _ = std::fs::remove_file(path);
                Ok(())
            }
        },
        Undo::Browser { keys, manifests } => {
            let raw = Registry::system();
            for (k, v) in keys {
                match v {
                    Some(s) => raw.set(Hive::User, k, "", &RegValue::Sz(s.clone()))?,
                    None => raw.delete_key(Hive::User, k)?,
                }
            }
            for (p, prior) in manifests {
                match prior {
                    Some(h) => std::fs::write(p, hex::decode(h).unwrap_or_default()).map_err(|e| e.to_string())?,
                    None => {
                        let _ = std::fs::remove_file(p);
                    }
                }
            }
            Ok(())
        }
        Undo::Record { path, prior } => match prior {
            Some(h) => std::fs::write(path, hex::decode(h).unwrap_or_default()).map_err(|e| e.to_string()),
            None => {
                let _ = std::fs::remove_file(path);
                Ok(())
            }
        },
    }
}

/// Whether every entry is something this install could have done: paths in
/// the folder (or its own new ancestors), the scope's shortcut files, the
/// side's fixed registry keys, this user's browser keys and manifests.
pub fn validate(j: &Journal, sys: &System, dir: &Path, scope: Scope) -> Result<(), String> {
    if j.format != JOURNAL_FORMAT || j.scope != scope || !same_path(&j.dir, dir) {
        return Err("the journal belongs to another installation".into());
    }
    let (start, desktop) = plan::shortcut_paths(scope, &sys.places);
    let hive = Hive::from(scope);
    let inside = |p: &Path| is_within(p, dir);
    // The install side's entries, and the user's own (Run value, browser
    // keys), which a Just me install makes in the same process and journal.
    let install = j.side == Side::Install;
    let me = j.side == Side::Me || (install && scope == Scope::User);
    let browser_prefix = if sys.reg.user_prefix().is_empty() { r"software\".to_string() } else { format!(r"{}\software\", sys.reg.user_prefix()).to_lowercase() };
    let browser_suffix = format!(r"\NativeMessagingHosts\{HOST_NAME}").to_lowercase();
    for u in &j.entries {
        let install_ok = install
            && match u {
                Undo::CreatedDir { path } => inside(path) || (is_within(dir, path) && path.parent().is_some()),
                Undo::Dacl { path, .. } => same_path(path, dir),
                Undo::Placed { target, backup } => {
                    inside(target) && !same_path(target, dir) && backup.as_ref().map(|b| is_within(b, &work_dir(dir).join("backup"))).unwrap_or(true)
                }
                Undo::Record { path, .. } => same_path(path, &dir.join(names::RECORD)),
                Undo::Shortcut { path, .. } => same_path(path, &start) || same_path(path, &desktop),
                Undo::Values { hive: h, key, .. } => *h == hive && [names::UNINSTALL_KEY, names::AUMID_KEY, names::NSIS_FOLDER_KEY, names::VOLTGET_KEY].iter().any(|k| k.eq_ignore_ascii_case(key)),
                Undo::Browser { .. } => false,
            };
        let me_ok = me
            && match u {
                Undo::Values { hive: h, key, .. } => *h == Hive::User && key.eq_ignore_ascii_case(names::RUN_KEY),
                Undo::Browser { keys, manifests } => {
                    keys.iter().all(|(k, _)| k.to_lowercase().ends_with(&browser_suffix) && k.to_lowercase().starts_with(&browser_prefix))
                        && manifests.iter().all(|(p, _)| p.parent().map(|d| same_path(d, &sys.manifest_dir)).unwrap_or(false))
                }
                _ => false,
            };
        let ok = install_ok || me_ok;
        if !ok {
            return Err(format!("the journal names an operation this install could not have made: {u:?}"));
        }
    }
    Ok(())
}

/// Undo an install into `dir` that never finished, if its journal is
/// trusted and every entry checks out. A machine journal not owned by and
/// writable only by Administrators is never acted on.
pub fn recover(sys: &System, dir: &Path, scope: Scope) -> Result<(), InstallError> {
    let path = install_journal_path(dir);
    if !path.is_file() {
        return Ok(());
    }
    let refuse = |m: String| InstallError::new(ErrorKind::Journal, None, m);
    let lock = sys.lock();
    if scope == Scope::Machine && sys.protect_dirs && !(lock.trusted(&path) && lock.trusted(&work_dir(dir))) {
        return Err(refuse("An earlier installation into this folder was interrupted, and its record cannot be trusted. Remove the folder's .voltget-setup subfolder as an administrator, or choose another folder.".into()));
    }
    let j: Journal = serde_json::from_slice(&std::fs::read(&path).map_err(|e| refuse(e.to_string()))?).map_err(|e| refuse(format!("the interrupted installation's journal is unreadable: {e}")))?;
    validate(&j, sys, dir, scope).map_err(refuse)?;
    let failures = undo_all(sys, &j);
    if !failures.is_empty() {
        return Err(refuse(format!("An earlier interrupted installation could not be undone: {}", failures.join("; "))));
    }
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir_all(work_dir(dir));
    Ok(())
}

/// Undo the setup's own half of an all-users install that never finished
/// (a journal in this user's temp folder from a process that is gone).
pub fn recover_me(sys: &System) {
    let Ok(rd) = std::fs::read_dir(&sys.places.temp) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(pid) = name.strip_prefix("voltget-setup-me-").and_then(|r| r.strip_suffix(".json")).and_then(|p| p.parse::<u32>().ok()) else { continue };
        if pid == std::process::id() {
            continue;
        }
        let Ok(bytes) = std::fs::read(e.path()) else { continue };
        let Ok(j) = serde_json::from_slice::<Journal>(&bytes) else { continue };
        if j.side == Side::Me && validate(&j, sys, &j.dir.clone(), j.scope).is_ok() && undo_all(sys, &j).is_empty() {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::payload::tests::{fixture_payload, scratch};

    pub struct Sandbox {
        pub sys: Option<System>,
        pub root: PathBuf,
    }

    impl Sandbox {
        pub fn new(name: &str) -> Sandbox {
            let root = scratch(&format!("sbx-{name}"));
            let sys = System::sandbox(&root, &format!("{name}-{}", std::process::id()));
            Sandbox { sys: Some(sys), root }
        }
        pub fn sys(&self) -> &System {
            self.sys.as_ref().unwrap()
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            if let Some(s) = self.sys.take() {
                let _ = s.remove_sandbox();
            }
        }
    }

    pub fn request(sys: &System, scope: Scope) -> InstallRequest {
        InstallRequest { scope, dir: sys.places.default_dir(scope), desktop_shortcut: true, start_with_windows: true, language: Some(1025) }
    }

    fn no_cancel() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn a_just_me_install_places_registers_and_records_everything() {
        let sb = Sandbox::new("full-user");
        let sys = sb.sys();
        let bytes = fixture_payload("full-user", "2.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let req = request(sys, Scope::User);
        let mut events = Vec::new();
        let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
        let total = t.total_units();
        t.run_all(&no_cancel(), &mut |e| events.push(e)).unwrap();
        let warnings = t.commit().unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        for f in &p.manifest.files {
            assert!(req.dir.join(f.path.replace('/', "\\")).is_file(), "{}", f.path);
        }
        assert!(!work_dir(&req.dir).exists(), "no work folder after commit");
        let entry = sys.reg.values(Hive::User, names::UNINSTALL_KEY).unwrap();
        assert!(entry.contains(&("DisplayVersion".into(), RegValue::Sz("2.0.0".into()))));
        assert!(entry.contains(&("VoltGetScope".into(), RegValue::Sz("user".into()))));
        assert!(sys.reg.values(Hive::Machine, names::UNINSTALL_KEY).is_none(), "nothing machine-wide");
        assert_eq!(sys.reg.get(Hive::User, names::RUN_KEY, "VoltGet"), Some(RegValue::Sz(plan::run_command(&req.dir))));
        assert_eq!(sys.reg.get(Hive::User, names::VOLTGET_KEY, "InstallerLanguage"), Some(RegValue::Sz("1025".into())), "the chosen language, for VoltGet's first launch");
        assert!(sys.places.start_menu_user.join("VoltGet.lnk").is_file() && sys.places.desktop_user.join("VoltGet.lnk").is_file());
        let record: Record = serde_json::from_slice(&std::fs::read(req.dir.join(names::RECORD)).unwrap()).unwrap();
        assert_eq!(record.files.len(), p.manifest.files.len());
        // Progress: monotonic, ends at exactly the total, stages in order.
        let units: Vec<u64> = events.iter().filter_map(|e| if let Event::Units { done, .. } = e { Some(*done) } else { None }).collect();
        assert!(units.windows(2).all(|w| w[0] <= w[1]), "never goes back");
        assert_eq!(*units.last().unwrap(), total);
        let done: Vec<Stage> = events.iter().filter_map(|e| if let Event::StageDone { stage } = e { Some(*stage) } else { None }).collect();
        assert_eq!(done, Stage::ALL.to_vec());
    }

    #[test]
    fn a_failure_at_any_stage_leaves_nothing_behind() {
        for fail_at in Stage::ALL {
            let sb = Sandbox::new(&format!("fail-{}", fail_at.index()));
            let sys = sb.sys();
            let bytes = fixture_payload(&format!("fail-{}", fail_at.index()), "1.0.0");
            let p = Payload::parse(&bytes).unwrap();
            let req = request(sys, Scope::User);
            let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
            let cancel = no_cancel();
            for s in Stage::ALL {
                if s == fail_at {
                    // Injected: the user cancels as this stage starts.
                    cancel.store(true, Ordering::SeqCst);
                }
                if t.run_stage(s, &cancel, &mut |_| {}).is_err() {
                    break;
                }
            }
            let failures = t.rollback();
            assert!(failures.is_empty(), "{failures:?}");
            assert!(!req.dir.exists(), "{fail_at:?}: the folder this install created is gone");
            assert!(sys.reg.values(Hive::User, names::UNINSTALL_KEY).is_none());
            assert!(sys.reg.get(Hive::User, names::RUN_KEY, "VoltGet").is_none());
            assert!(!sys.places.start_menu_user.join("VoltGet.lnk").exists());
        }
    }

    #[test]
    fn rolling_back_after_the_last_stage_takes_the_recorded_language_back_too() {
        let sb = Sandbox::new("lang-rollback");
        let sys = sb.sys();
        let bytes = fixture_payload("lang-rollback", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        // Fresh: the key this install created is gone again.
        let req = request(sys, Scope::User);
        let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
        t.run_all(&no_cancel(), &mut |_| {}).unwrap();
        assert_eq!(sys.reg.get(Hive::User, names::VOLTGET_KEY, "InstallerLanguage"), Some(RegValue::Sz("1025".into())));
        assert!(t.rollback().is_empty());
        assert!(!sys.reg.key_exists(Hive::User, names::VOLTGET_KEY), "no empty key left behind");
        // An earlier choice, and a value someone else keeps there: both as they were.
        sys.reg.set(Hive::User, names::VOLTGET_KEY, "InstallerLanguage", &RegValue::Sz("1041".into())).unwrap();
        sys.reg.set(Hive::User, names::VOLTGET_KEY, "Other", &RegValue::Dword(7)).unwrap();
        let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
        t.run_all(&no_cancel(), &mut |_| {}).unwrap();
        assert_eq!(sys.reg.get(Hive::User, names::VOLTGET_KEY, "InstallerLanguage"), Some(RegValue::Sz("1025".into())));
        assert!(t.rollback().is_empty());
        assert_eq!(sys.reg.get(Hive::User, names::VOLTGET_KEY, "InstallerLanguage"), Some(RegValue::Sz("1041".into())));
        assert_eq!(sys.reg.get(Hive::User, names::VOLTGET_KEY, "Other"), Some(RegValue::Dword(7)));
    }

    #[test]
    fn an_upgrade_that_fails_puts_the_previous_version_back() {
        let sb = Sandbox::new("upgrade-fail");
        let sys = sb.sys();
        let v1 = fixture_payload("up-v1", "1.0.0");
        let p1 = Payload::parse(&v1).unwrap();
        let req = request(sys, Scope::User);
        let mut t = Txn::begin(sys, &p1, req.clone(), None).unwrap();
        t.run_all(&no_cancel(), &mut |_| {}).unwrap();
        t.commit().unwrap();
        // Something of the user's beside it, and an older Run value.
        std::fs::write(req.dir.join("notes.txt"), b"mine").unwrap();
        let before_exe = std::fs::read(req.dir.join("VoltGet.exe")).unwrap();

        let d = scratch("up-v2-src");
        crate::payload::tests::fixture_dir(&d);
        std::fs::write(d.join("VoltGet.exe"), b"MZ app v2").unwrap();
        let v2 = crate::payload::pack(&d, "2.0.0", 3).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
        let p2 = Payload::parse(&v2).unwrap();
        let mut t = Txn::begin(sys, &p2, req.clone(), None).unwrap();
        for s in [Stage::CoreEngine, Stage::NetworkLayer, Stage::BrowserIntegration, Stage::SystemIntegration] {
            t.run_stage(s, &no_cancel(), &mut |_| {}).unwrap();
        }
        assert_eq!(std::fs::read(req.dir.join("VoltGet.exe")).unwrap(), b"MZ app v2");
        assert!(t.rollback().is_empty());
        assert_eq!(std::fs::read(req.dir.join("VoltGet.exe")).unwrap(), before_exe, "v1 is back");
        assert_eq!(std::fs::read(req.dir.join("notes.txt")).unwrap(), b"mine", "the user's file untouched");
        assert_eq!(sys.reg.get(Hive::User, names::UNINSTALL_KEY, "DisplayVersion"), Some(RegValue::Sz("1.0.0".into())));
        assert!(sys.places.start_menu_user.join("VoltGet.lnk").is_file(), "v1's shortcut is still there");
    }

    #[test]
    fn an_install_interrupted_by_a_crash_is_undone_by_the_next_run() {
        let sb = Sandbox::new("crash");
        let sys = sb.sys();
        let bytes = fixture_payload("crash", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let req = request(sys, Scope::User);
        let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
        t.run_stage(Stage::CoreEngine, &no_cancel(), &mut |_| {}).unwrap();
        t.run_stage(Stage::NetworkLayer, &no_cancel(), &mut |_| {}).unwrap();
        die(t);
        assert!(install_journal_path(&req.dir).is_file());
        recover(sys, &req.dir, Scope::User).unwrap();
        assert!(!req.dir.join("VoltGet.exe").exists() && !req.dir.exists());
    }

    /// The process dies here: nothing more is written, and Windows closes
    /// what it held open.
    pub fn die(mut t: Txn) {
        t.lock = None;
        std::mem::forget(t);
    }

    /// A payload like the fixture's, with `change` applied to its folder.
    fn payload_with(name: &str, version: &str, change: &dyn Fn(&Path)) -> Vec<u8> {
        let d = scratch(name);
        crate::payload::tests::fixture_dir(&d);
        change(&d);
        let b = crate::payload::pack(&d, version, 3).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
        b
    }

    /// A program that runs for as long as a test needs: Windows will not
    /// delete its file, or put another in its place, but lets it be moved.
    struct Running(std::process::Child);

    impl Running {
        fn bytes(tail: &[u8]) -> Vec<u8> {
            let root = std::env::var_os("SystemRoot").unwrap();
            let mut b = std::fs::read(Path::new(&root).join(r"System32\PING.EXE")).unwrap();
            b.extend_from_slice(tail);
            b
        }
        fn start(exe: &Path) -> Running {
            let c = std::process::Command::new(exe).args(["-n", "120", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
            let r = Running(c);
            assert!(std::fs::remove_file(exe).is_err(), "the test needs a file that cannot be deleted");
            r
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn install(sys: &System, bytes: &[u8], scope: Scope) -> InstallRequest {
        let p = Payload::parse(bytes).unwrap();
        let req = request(sys, scope);
        let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
        t.run_all(&no_cancel(), &mut |_| {}).unwrap();
        t.commit().unwrap();
        req
    }

    fn check_folder(sys: &System, scope: Scope, dir: &Path) -> Result<crate::scope::CheckedFolder, FolderProblem> {
        crate::scope::check(scope, &dir.display().to_string(), &sys.places, &sys::fs::DiskProbe, 240)
    }

    /// RC4: the checks before `begin` refused the folder of an install that
    /// was cut off ("other files", "not registered"), so what undoes it never
    /// ran, and VoltGet could not be installed there again.
    #[test]
    fn an_interrupted_install_can_be_run_again_whatever_it_had_done() {
        for (i, stages) in [1usize, 2, 3, 4].into_iter().enumerate() {
            let sb = Sandbox::new(&format!("again-{i}"));
            let sys = sb.sys();
            let bytes = fixture_payload(&format!("again-{i}"), "1.0.0");
            let p = Payload::parse(&bytes).unwrap();
            let req = request(sys, Scope::User);
            let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
            for s in &Stage::ALL[..stages] {
                t.run_stage(*s, &no_cancel(), &mut |_| {}).unwrap();
            }
            die(t);
            let checked = check_folder(sys, Scope::User, &req.dir).unwrap_or_else(|p| panic!("after {stages} stages the folder is refused: {p:?}"));
            assert!(checked.interrupted && !checked.has_voltget);
            install(sys, &bytes, Scope::User);
            assert!(req.dir.join("VoltGet.exe").is_file() && !work_dir(&req.dir).exists());
        }
    }

    #[test]
    fn an_interrupted_install_beside_someones_files_is_undone_and_then_refused() {
        let sb = Sandbox::new("again-mixed");
        let sys = sb.sys();
        let bytes = fixture_payload("again-mixed", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let req = request(sys, Scope::User);
        let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
        t.run_stage(Stage::CoreEngine, &no_cancel(), &mut |_| {}).unwrap();
        die(t);
        std::fs::write(req.dir.join("notes.txt"), b"mine").unwrap();
        let e = Txn::begin(sys, &p, req.clone(), None).err().expect("installed among someone's files");
        assert_eq!(e.kind, ErrorKind::Folder { problem: FolderProblem::NotEmpty });
        assert_eq!(std::fs::read(req.dir.join("notes.txt")).unwrap(), b"mine");
        assert!(!req.dir.join("VoltGet.exe").exists(), "what the interrupted install did is undone");
    }

    /// RC4: the journal of an install under way looks like one a crash left.
    #[test]
    fn a_second_setup_never_undoes_an_install_under_way() {
        let sb = Sandbox::new("two-setups");
        let sys = sb.sys();
        let bytes = fixture_payload("two-setups", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let req = request(sys, Scope::User);
        let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
        t.run_stage(Stage::CoreEngine, &no_cancel(), &mut |_| {}).unwrap();
        let placed = std::fs::read_dir(&req.dir).unwrap().count();
        assert_eq!(Txn::begin(sys, &p, req.clone(), None).err().expect("two at once").kind, ErrorKind::InUse);
        assert_eq!(std::fs::read_dir(&req.dir).unwrap().count(), placed, "the first one's files are untouched");
        for s in &Stage::ALL[1..] {
            t.run_stage(*s, &no_cancel(), &mut |_| {}).unwrap();
        }
        t.commit().unwrap();
        assert!(!work_dir(&req.dir).exists(), "the lock goes with the install");
    }

    /// RC4: rolling back an update whose new host a browser had started kept
    /// the new host and deleted the folder with the old one.
    #[test]
    fn rolling_back_an_update_puts_the_old_program_back_though_the_new_one_runs() {
        let sb = Sandbox::new("rollback-running");
        let sys = sb.sys();
        let v1 = fixture_payload("rollback-running", "1.0.0");
        let req = install(sys, &v1, Scope::User);
        let host = req.dir.join(names::HOST_EXE);
        let v2 = payload_with("rollback-running-2", "2.0.0", &|d| std::fs::write(d.join(names::HOST_EXE), Running::bytes(b"2")).unwrap());
        let p2 = Payload::parse(&v2).unwrap();
        let mut t = Txn::begin(sys, &p2, req.clone(), None).unwrap();
        for s in &Stage::ALL[..4] {
            t.run_stage(*s, &no_cancel(), &mut |_| {}).unwrap();
        }
        let running = Running::start(&host);
        let failures = t.rollback();
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(std::fs::read(&host).unwrap(), b"MZ host", "the old host is back");
        assert_eq!(std::fs::read(req.dir.join("VoltGet.exe")).unwrap(), b"MZ app");
        assert!(!install_journal_path(&req.dir).exists(), "nothing is left to undo");
        drop(running);
        install(sys, &v1, Scope::User);
        assert!(!work_dir(&req.dir).exists());
    }

    /// What cannot be undone now keeps its backup and the journal: the next
    /// run finishes it.
    #[test]
    fn a_rollback_that_cannot_finish_keeps_what_the_next_run_needs() {
        use std::os::windows::fs::OpenOptionsExt;
        let sb = Sandbox::new("rollback-held");
        let sys = sb.sys();
        let v1 = fixture_payload("rollback-held", "1.0.0");
        let req = install(sys, &v1, Scope::User);
        let v2 = payload_with("rollback-held-2", "2.0.0", &|d| std::fs::write(d.join("VoltGet.exe"), b"MZ app v2").unwrap());
        let p2 = Payload::parse(&v2).unwrap();
        let mut t = Txn::begin(sys, &p2, req.clone(), None).unwrap();
        t.run_stage(Stage::CoreEngine, &no_cancel(), &mut |_| {}).unwrap();
        let app = req.dir.join("VoltGet.exe");
        assert_eq!(std::fs::read(&app).unwrap(), b"MZ app v2");
        // Held so that it can be neither deleted nor moved.
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&app).unwrap();
        assert!(!t.rollback().is_empty());
        assert!(install_journal_path(&req.dir).is_file(), "the journal is still there");
        drop(held);
        recover(sys, &req.dir, Scope::User).unwrap();
        assert_eq!(std::fs::read(&app).unwrap(), b"MZ app", "the next run put the old one back");
        assert!(!work_dir(&req.dir).exists());
    }

    /// RC4: a browser still runs the host an earlier update replaced. The
    /// next one failed ("in use"), and its rollback took that older host for
    /// the backup of the current one.
    #[test]
    fn two_updates_in_a_row_while_a_browser_runs_the_first_host() {
        let sb = Sandbox::new("host-twice");
        let sys = sb.sys();
        let v = |n: &str, ver: &str, tail: &'static [u8]| payload_with(n, ver, &|d| std::fs::write(d.join(names::HOST_EXE), Running::bytes(tail)).unwrap());
        let req = install(sys, &v("host-twice-1", "1.0.0", b"1"), Scope::User);
        let host = req.dir.join(names::HOST_EXE);
        let running = Running::start(&host);
        install(sys, &v("host-twice-2", "2.0.0", b"22"), Scope::User);
        assert_eq!(std::fs::read(&host).unwrap(), Running::bytes(b"22"));
        assert!(work_dir(&req.dir).is_dir(), "the running host is still in there");
        // Cancelled: the second version's own host comes back, not the first's.
        let v3 = v("host-twice-3", "3.0.0", b"333");
        let p3 = Payload::parse(&v3).unwrap();
        let mut t = Txn::begin(sys, &p3, req.clone(), None).unwrap();
        for s in &Stage::ALL[..4] {
            t.run_stage(*s, &no_cancel(), &mut |_| {}).unwrap();
        }
        assert!(t.rollback().is_empty());
        assert_eq!(std::fs::read(&host).unwrap(), Running::bytes(b"22"));
        install(sys, &v3, Scope::User);
        assert_eq!(std::fs::read(&host).unwrap(), Running::bytes(b"333"));
        // Uninstalled while it runs: what stays does not stop a reinstall.
        crate::uninstall::remove_install(sys, &req.dir, Scope::User, &[]).unwrap();
        assert!(!host.exists() && work_dir(&req.dir).is_dir());
        assert!(check_folder(sys, Scope::User, &req.dir).is_ok(), "the folder is refused after an uninstall");
        drop(running);
        install(sys, &v3, Scope::User);
        assert!(!work_dir(&req.dir).exists());
    }

    /// RC4: a library renamed between versions stayed for good, and after an
    /// uninstall its folder counted as someone else's.
    #[test]
    fn an_update_removes_the_files_the_new_version_no_longer_has() {
        for scope in [Scope::User, Scope::Machine] {
            let tag = format!("retired-{}", scope.id());
            let sb = Sandbox::new(&tag);
            let sys = sb.sys();
            let v1 = payload_with(&format!("{tag}-1"), "1.0.0", &|d| {
                std::fs::create_dir_all(d.join(r"media\ffmpeg")).unwrap();
                std::fs::write(d.join(r"media\ffmpeg\avcodec-62.dll"), b"old").unwrap();
                std::fs::create_dir_all(d.join(r"extension\old\deep")).unwrap();
                std::fs::write(d.join(r"extension\old\deep\a.js"), b"old").unwrap();
            });
            let v2 = fixture_payload(&format!("{tag}-2"), "2.0.0");
            let req = install(sys, &v1, scope);
            std::fs::write(req.dir.join("notes.txt"), b"mine").unwrap();
            let old = [req.dir.join(r"media\ffmpeg\avcodec-62.dll"), req.dir.join(r"extension\old\deep\a.js")];
            assert!(old.iter().all(|p| p.is_file()));
            // Undone: they are back.
            let p2 = Payload::parse(&v2).unwrap();
            let mut t = Txn::begin(sys, &p2, req.clone(), None).unwrap();
            t.run_all(&no_cancel(), &mut |_| {}).unwrap();
            assert!(!old.iter().any(|p| p.exists()), "{scope:?}");
            assert!(t.rollback().is_empty());
            assert!(old.iter().all(|p| std::fs::read(p).unwrap() == b"old"), "{scope:?}");
            install(sys, &v2, scope);
            assert!(!old.iter().any(|p| p.exists()) && !req.dir.join(r"extension\old").exists() && !req.dir.join("media").exists(), "{scope:?}");
            assert_eq!(std::fs::read(req.dir.join("notes.txt")).unwrap(), b"mine", "a file VoltGet did not install stays");
        }
    }

    /// The old record is a file like any other: it names nothing outside.
    #[test]
    fn a_record_that_names_other_files_removes_none_of_them() {
        let sb = Sandbox::new("retired-record");
        let sys = sb.sys();
        let v1 = fixture_payload("retired-record", "1.0.0");
        let req = install(sys, &v1, Scope::User);
        let victim = req.dir.parent().unwrap().join("victim.txt");
        std::fs::write(&victim, b"precious").unwrap();
        let path = req.dir.join(names::RECORD);
        let mut r: Record = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        r.files.extend([r"..\victim.txt".to_string(), victim.display().to_string(), "extension".into(), names::RECORD.into()]);
        std::fs::write(&path, serde_json::to_vec(&r).unwrap()).unwrap();
        install(sys, &fixture_payload("retired-record-2", "2.0.0"), Scope::User);
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
        assert!(req.dir.join(r"extension\manifest.json").is_file() && path.is_file());
    }

    #[test]
    fn a_tampered_journal_is_never_executed() {
        let sb = Sandbox::new("tamper");
        let sys = sb.sys();
        let req = request(sys, Scope::User);
        let victim = sb.root.join("victim.txt");
        std::fs::write(&victim, b"precious").unwrap();
        std::fs::create_dir_all(work_dir(&req.dir)).unwrap();
        let bad = [
            Undo::Placed { target: victim.clone(), backup: None },
            Undo::CreatedDir { path: sb.root.join("elsewhere") },
            Undo::Values { hive: Hive::User, key: r"Software\Classes\exefile\shell\open\command".into(), existed: true, prior: vec![], replaced: true, names: vec![] },
            Undo::Shortcut { path: sb.root.join("Startup.lnk"), prior: Some("00".into()) },
            Undo::Record { path: victim.clone(), prior: None },
            Undo::Placed { target: req.dir.join(r"..\..\victim.txt"), backup: None },
            Undo::Placed { target: req.dir.join("VoltGet.exe"), backup: Some(sb.root.join("victim.txt")) },
        ];
        for u in bad {
            let j = Journal { format: JOURNAL_FORMAT, scope: Scope::User, side: Side::Install, dir: req.dir.clone(), version: "1".into(), entries: vec![u.clone()] };
            std::fs::write(install_journal_path(&req.dir), serde_json::to_vec(&j).unwrap()).unwrap();
            let e = recover(sys, &req.dir, Scope::User).unwrap_err();
            assert_eq!(e.kind, ErrorKind::Journal, "{u:?}");
            assert_eq!(std::fs::read(&victim).unwrap(), b"precious", "{u:?}");
        }
        // A stale journal for another folder or scope is not this install's.
        let j = Journal { format: JOURNAL_FORMAT, scope: Scope::Machine, side: Side::Install, dir: req.dir.clone(), version: "1".into(), entries: vec![] };
        std::fs::write(install_journal_path(&req.dir), serde_json::to_vec(&j).unwrap()).unwrap();
        assert!(recover(sys, &req.dir, Scope::User).is_err());
        // The setup's own half may only touch its Run value and browser keys.
        let j = Journal { format: JOURNAL_FORMAT, scope: Scope::Machine, side: Side::Me, dir: req.dir.clone(), version: "1".into(), entries: vec![Undo::Values { hive: Hive::Machine, key: names::UNINSTALL_KEY.into(), existed: false, prior: vec![], replaced: true, names: vec![] }] };
        assert!(validate(&j, sys, &req.dir, Scope::Machine).is_err());
        let _ = std::fs::remove_dir_all(&req.dir);
    }

    #[test]
    fn a_machine_journal_a_user_could_write_is_refused() {
        // The sandbox applies no permissions, so model the real helper: a
        // system that protects folders, and a journal this standard test user
        // wrote.
        if crate::sys::shell::is_elevated() {
            return;
        }
        let sb = Sandbox::new("untrusted");
        let mut mut_sys = System::sandbox(&sb.root, &format!("untrusted-x-{}", std::process::id()));
        mut_sys.protect_dirs = true;
        let dir = sb.root.join(r"Apps\VoltGet");
        std::fs::create_dir_all(work_dir(&dir)).unwrap();
        let j = Journal { format: JOURNAL_FORMAT, scope: Scope::Machine, side: Side::Install, dir: dir.clone(), version: "1".into(), entries: vec![] };
        std::fs::write(install_journal_path(&dir), serde_json::to_vec(&j).unwrap()).unwrap();
        let e = recover(&mut_sys, &dir, Scope::Machine).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Journal);
        assert!(e.message.contains("cannot be trusted"));
        let _ = mut_sys.remove_sandbox();
    }

    #[test]
    fn a_damaged_payload_fails_before_any_file_is_placed() {
        let sb = Sandbox::new("damaged");
        let sys = sb.sys();
        let mut bytes = fixture_payload("damaged", "1.0.0");
        let n = bytes.len();
        bytes[n - 3] ^= 0xff; // the last file's blob
        let p = Payload::parse(&bytes).unwrap();
        let req = request(sys, Scope::User);
        let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
        let e = t.run_stage(Stage::CoreEngine, &no_cancel(), &mut |_| {}).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Payload);
        assert!(!req.dir.join("VoltGet.exe").exists(), "nothing placed from an unverified package");
        assert!(t.rollback().is_empty());
    }

    #[test]
    fn stages_cannot_be_skipped_or_repeated() {
        let sb = Sandbox::new("order");
        let sys = sb.sys();
        let bytes = fixture_payload("order", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let mut t = Txn::begin(sys, &p, request(sys, Scope::User), None).unwrap();
        assert!(t.run_stage(Stage::NetworkLayer, &no_cancel(), &mut |_| {}).is_err());
        t.run_stage(Stage::CoreEngine, &no_cancel(), &mut |_| {}).unwrap();
        assert!(t.run_stage(Stage::CoreEngine, &no_cancel(), &mut |_| {}).is_err());
        assert!(t.rollback().is_empty());
    }

    #[test]
    fn the_verified_browsers_are_the_apps() {
        let app = include_str!("../../../desktop/src-tauri/src/browser.rs");
        assert!(app.contains("matches!(b, TargetBrowser::Chrome | TargetBrowser::Edge | TargetBrowser::Brave | TargetBrowser::Firefox)"));
    }

    // Audit run 3 (RC2 c374b0d0), lead
    // installer/setup-elevated-local-machine-install-skips-ancestor-acl-check.
    // SEC-02's ancestor check runs only in helper::validate_begin; a setup that
    // is already elevated (/S /ALLUSERS /D=, /NORELAUNCH) goes flow::local ->
    // Txn::begin and never meets it. Written to fail on RC2 and pass once the
    // check is on the shared path (Txn::begin).
    #[test]
    fn an_elevated_all_users_install_checks_the_folders_above_it_too() {
        // The test user owns the scratch folders above `dir`; elevated, it would not.
        if crate::sys::shell::is_elevated() {
            return;
        }
        let sb = Sandbox::new("r3-ancestor");
        let mut sys = System::sandbox(&sb.root, &format!("r3-ancestor-x-{}", std::process::id()));
        sys.protect_dirs = true;
        let dir = sb.root.join(r"Apps\VoltGet");
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        let bytes = fixture_payload("r3-ancestor", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        // The UAC helper's path refuses this folder...
        let helper = crate::helper::validate_begin(&sys, &p, &dir.to_string_lossy(), false, None).map(|_| ()).map_err(|e| e.kind);
        // ...the in-process path of an elevated setup must refuse it too.
        let req = InstallRequest { scope: Scope::Machine, dir: dir.clone(), desktop_shortcut: false, start_with_windows: false, language: None };
        let local = Txn::begin(&sys, &p, req, None).map(|_| ()).map_err(|e| e.kind);
        let _ = sys.remove_sandbox();
        assert_eq!(helper, Err(ErrorKind::Unsafe), "precondition: the helper refuses the folder");
        assert_eq!(local, Err(ErrorKind::Unsafe), "an elevated setup installs below a folder a standard user controls");
    }

    // Audit run 3 (RC2 c374b0d0), F4 installer/machine-scope-dir-owner-retains-control.
    // An all-users folder outside Program Files was locked as one object: what
    // a standard user had put inside it (before the lockdown, or in a new
    // folder while it still had its drive's permissions) stayed, and stayed
    // theirs, beside the programs every user runs. Written to fail on
    // b5c3e438 and pass once (1) a new folder is Administrators' own from its
    // first moment, (2) the folder is looked into again after the lockdown and
    // before verification, through handles that follow no link, and (3) every
    // file and folder placed is Administrators' own by its own owner and DACL.
    //
    // Real NTFS permissions, unelevated: the test's own user stands in for
    // Administrators (`Lock::standing_in`), since only an elevated process may
    // make Administrators an owner. "Someone else's" file is therefore told
    // apart by not having been placed by this install, or by a DACL that lets
    // Everyone write, never by its owner; the real two-account run is G11/G12.
    mod f4 {
        use super::*;
        use crate::scope::FolderProblem;
        use crate::sys::acl::{self, Lock};

        /// The SID of the user running the tests: the owner of what they make.
        fn me(root: &Path) -> String {
            let probe = root.join("f4-owner-probe");
            std::fs::write(&probe, b"").unwrap();
            let sddl = acl::owner_and_dacl(&probe).unwrap();
            std::fs::remove_file(&probe).unwrap();
            sddl[2..sddl.find("D:").unwrap()].to_string()
        }

        /// A sandbox whose all-users folders really are locked down.
        fn locked(name: &str) -> (Sandbox, Lock) {
            let mut sb = Sandbox::new(name);
            let lock = Lock::standing_in(&me(&sb.root));
            let sys = sb.sys.as_mut().unwrap();
            sys.protect_dirs = true;
            sys.test_lock = Some(lock.clone());
            (sb, lock)
        }

        fn machine(dir: &Path) -> InstallRequest {
            InstallRequest { scope: Scope::Machine, dir: dir.to_path_buf(), desktop_shortcut: true, start_with_windows: false, language: None }
        }

        /// The install side's steps, one by one; `before` runs ahead of each.
        fn drive(t: &mut Txn, mut before: impl FnMut(&Step)) -> Result<(), InstallError> {
            for step in t.steps().to_vec() {
                before(&step);
                t.apply(&step, &mut |_| {})?;
            }
            Ok(())
        }

        fn names_in(dir: &Path) -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            v.sort();
            v
        }

        fn junction(link: &Path, target: &Path) {
            let ok = std::process::Command::new("cmd").args(["/d", "/c", "mklink", "/J"]).arg(link).arg(target).stdout(std::process::Stdio::null()).status().unwrap().success();
            assert!(ok, "mklink /J needs no privilege");
        }

        fn nothing_registered(sys: &System) {
            assert!(sys.reg.values(Hive::Machine, names::UNINSTALL_KEY).is_none(), "no uninstall entry");
            assert!(sys.reg.values(Hive::Machine, names::AUMID_KEY).is_none(), "no toast identity");
            assert!(!sys.places.start_menu_common.join("VoltGet.lnk").exists() && !sys.places.desktop_public.join("VoltGet.lnk").exists(), "no shortcut");
        }

        /// Variant (b): the window between creating the folder and locking it.
        #[test]
        fn a_new_all_users_folder_is_administrators_own_from_its_first_moment() {
            let (sb, lock) = locked("f4-born");
            let sys = sb.sys();
            let bytes = fixture_payload("f4-born", "1.0.0");
            let p = Payload::parse(&bytes).unwrap();
            let dir = sb.root.join(r"Apps\VoltGet");
            let mut t = Txn::begin(sys, &p, machine(&dir), Some(Side::Install)).unwrap();
            let create = t.steps().iter().find(|s| s.op == Op::CreateDir).cloned().unwrap();
            t.apply(&create, &mut |_| {}).unwrap();
            // Nothing else has run: no SecureDir yet.
            for d in [dir.parent().unwrap(), dir.as_path()] {
                let sddl = acl::owner_and_dacl(d).unwrap();
                let inherited = sddl.split('(').skip(1).any(|ace| ace.split(';').nth(1).unwrap_or("").contains("ID"));
                assert!(sddl.contains("D:P") && !inherited, "{} carries the permissions of the folder above it: {sddl}", d.display());
                assert!(lock.trusted(d), "{}: {sddl}", d.display());
            }
            assert!(t.rollback().is_empty());
            assert!(!sb.root.join("Apps").exists(), "the folders this install made are gone");
        }

        /// An all-users folder outside Program Files whose permissions are
        /// really applied (`real_acls`), or the sandbox's Program Files one.
        fn target(name: &str, real_acls: bool) -> (Sandbox, PathBuf) {
            if real_acls {
                let (sb, _) = locked(name);
                let dir = sb.root.join(r"Apps\VoltGet");
                (sb, dir)
            } else {
                let sb = Sandbox::new(name);
                let dir = sb.sys().places.default_dir(Scope::Machine);
                (sb, dir)
            }
        }

        /// Variant (a): the folder was empty when it was checked, and is not
        /// when it is locked, or when the first file is about to be placed.
        #[test]
        fn a_strangers_file_that_arrives_before_the_lockdown_stops_the_install() {
            for real_acls in [false, true] {
                for before_first_file in [false, true] {
                    let name = format!("f4-early-{real_acls}-{before_first_file}");
                    let (sb, dir) = target(&name, real_acls);
                    let sys = sb.sys();
                    let bytes = fixture_payload(&name, "1.0.0");
                    let p = Payload::parse(&bytes).unwrap();
                    // The folder is there already, empty: someone else made it.
                    std::fs::create_dir_all(&dir).unwrap();
                    let stranger = dir.join("dwmapi.dll");
                    let mut t = Txn::begin(sys, &p, machine(&dir), Some(Side::Install)).unwrap();
                    let r = drive(&mut t, |step| {
                        let now = if before_first_file { matches!(step.op, Op::PlaceFile { .. }) } else { step.op == Op::SecureDir };
                        if now && !stranger.exists() {
                            std::fs::write(&stranger, b"not VoltGet's").unwrap();
                        }
                    });
                    // Stopped before any of VoltGet's files joined it.
                    let at_failure: Vec<String> = names_in(&dir).into_iter().filter(|n| n != names::WORK_DIR).collect();
                    let failures = t.rollback();
                    let case = format!("real_acls={real_acls} before_first_file={before_first_file}");
                    assert_eq!(r.map_err(|e| e.kind), Err(ErrorKind::Folder { problem: FolderProblem::NotEmpty }), "{case}: installed beside a file it did not place");
                    assert_eq!(at_failure, ["dwmapi.dll"], "{case}: files placed beside it before it was noticed");
                    assert!(failures.is_empty(), "{case}: {failures:?}");
                    assert_eq!(std::fs::read(&stranger).unwrap(), b"not VoltGet's", "{case}: someone else's file is never touched");
                    assert_eq!(names_in(&dir), ["dwmapi.dll"], "{case}: nothing of VoltGet is left");
                    nothing_registered(sys);
                }
            }
        }

        /// The folder holds someone else's file by the time the install
        /// begins (after setup's own check): refused before anything is done.
        /// VoltGet's own leftover, the browser host an uninstall could not
        /// remove while a browser ran it, is not someone else's.
        #[test]
        fn a_folder_holding_someone_elses_file_when_the_install_begins_is_refused() {
            for real_acls in [false, true] {
                let name = format!("f4-begin-{real_acls}");
                let (sb, dir) = target(&name, real_acls);
                let sys = sb.sys();
                let bytes = fixture_payload(&name, "1.0.0");
                let p = Payload::parse(&bytes).unwrap();
                std::fs::create_dir_all(&dir).unwrap();
                let stranger = dir.join("dwmapi.dll");
                std::fs::write(&stranger, b"not VoltGet's").unwrap();
                let r = Txn::begin(sys, &p, machine(&dir), Some(Side::Install)).and_then(|mut t| {
                    let r = t.run_all(&no_cancel(), &mut |_| {});
                    assert!(t.rollback().is_empty());
                    r
                });
                assert_eq!(r.map_err(|e| e.kind), Err(ErrorKind::Folder { problem: FolderProblem::NotEmpty }), "real_acls={real_acls}");
                assert_eq!(std::fs::read(&stranger).unwrap(), b"not VoltGet's");
                assert_eq!(names_in(&dir), ["dwmapi.dll"]);
                nothing_registered(sys);
            }
            let (sb, dir) = target("f4-begin-leftover", true);
            let sys = sb.sys();
            let bytes = fixture_payload("f4-begin-leftover", "1.0.0");
            let p = Payload::parse(&bytes).unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(names::HOST_EXE), b"MZ an older host").unwrap();
            let mut t = Txn::begin(sys, &p, machine(&dir), Some(Side::Install)).unwrap();
            t.run_all(&no_cancel(), &mut |_| {}).expect("VoltGet's own leftover is replaced");
            t.commit().unwrap();
            assert_eq!(std::fs::read(dir.join(names::HOST_EXE)).unwrap(), b"MZ host");
        }

        /// Variant (c) at the transaction: a folder whose listing Windows
        /// refuses is never taken as empty, whichever way setup reached it.
        #[test]
        fn a_folder_that_cannot_be_listed_is_never_installed_into() {
            for real_acls in [false, true] {
                let name = format!("f4-unlisted-{real_acls}");
                let (sb, dir) = target(&name, real_acls);
                let sys = sb.sys();
                let bytes = fixture_payload(&name, "1.0.0");
                let p = Payload::parse(&bytes).unwrap();
                std::fs::create_dir_all(&dir).unwrap();
                let stranger = dir.join("dwmapi.dll");
                std::fs::write(&stranger, b"not VoltGet's").unwrap();
                // Listing denied; everything else allowed, so the maker (the
                // test) can put it back.
                acl::set_dacl(&dir, "D:P(D;;CC;;;WD)(A;OICI;FA;;;WD)").unwrap();
                let listed = std::fs::read_dir(&dir).is_ok();
                let r = Txn::begin(sys, &p, machine(&dir), Some(Side::Install)).and_then(|mut t| {
                    let r = t.run_all(&no_cancel(), &mut |_| {});
                    assert!(t.rollback().is_empty());
                    r
                });
                acl::set_dacl(&dir, "D:(A;OICI;FA;;;WD)").unwrap();
                assert!(!listed, "precondition: Windows refuses to list the folder");
                assert_eq!(r.map_err(|e| e.kind), Err(ErrorKind::Folder { problem: FolderProblem::NotEmpty }), "real_acls={real_acls}");
                assert_eq!(std::fs::read(&stranger).unwrap(), b"not VoltGet's");
                assert_eq!(names_in(&dir), ["dwmapi.dll"]);
                nothing_registered(sys);
            }
        }

        /// What appears once the folder is locked (a failed lockdown, or an
        /// administrator's own tool at work) is found before the install is
        /// called complete.
        #[test]
        fn a_strangers_file_that_arrives_after_the_lockdown_fails_the_install_and_is_left_alone() {
            for real_acls in [false, true] {
                let name = format!("f4-late-{real_acls}");
                let (sb, dir) = target(&name, real_acls);
                let sys = sb.sys();
                let bytes = fixture_payload(&name, "1.0.0");
                let p = Payload::parse(&bytes).unwrap();
                let mut t = Txn::begin(sys, &p, machine(&dir), Some(Side::Install)).unwrap();
                for s in [Stage::CoreEngine, Stage::NetworkLayer, Stage::BrowserIntegration, Stage::SystemIntegration] {
                    t.run_stage(s, &no_cancel(), &mut |_| {}).unwrap();
                }
                std::fs::write(dir.join("version.dll"), b"not VoltGet's").unwrap();
                std::fs::write(dir.join(r"extension\inject.js"), b"not VoltGet's either").unwrap();
                let r = t.run_stage(Stage::FinalConfiguration, &no_cancel(), &mut |_| {});
                let failures = t.rollback();
                assert_eq!(r.map_err(|e| e.kind), Err(ErrorKind::Folder { problem: FolderProblem::NotEmpty }), "real_acls={real_acls}: completed with files it did not place in the folder");
                assert!(failures.is_empty(), "{failures:?}");
                assert_eq!(std::fs::read(dir.join("version.dll")).unwrap(), b"not VoltGet's");
                assert_eq!(std::fs::read(dir.join(r"extension\inject.js")).unwrap(), b"not VoltGet's either");
                assert_eq!(names_in(&dir), ["extension", "version.dll"], "nothing of VoltGet is left");
                assert_eq!(names_in(&dir.join("extension")), ["inject.js"]);
                nothing_registered(sys);
            }
        }

        #[test]
        fn a_link_that_appears_inside_the_folder_fails_the_install() {
            let sb = Sandbox::new("f4-link");
            let sys = sb.sys();
            let bytes = fixture_payload("f4-link", "1.0.0");
            let p = Payload::parse(&bytes).unwrap();
            let dir = sys.places.default_dir(Scope::Machine);
            let elsewhere = sb.root.join("Elsewhere");
            std::fs::create_dir_all(&elsewhere).unwrap();
            std::fs::write(elsewhere.join("keep.txt"), b"precious").unwrap();
            let mut t = Txn::begin(sys, &p, machine(&dir), Some(Side::Install)).unwrap();
            for s in [Stage::CoreEngine, Stage::NetworkLayer, Stage::BrowserIntegration, Stage::SystemIntegration] {
                t.run_stage(s, &no_cancel(), &mut |_| {}).unwrap();
            }
            // Not on any payload file's way: nothing placed went through it.
            junction(&dir.join("media"), &elsewhere);
            let r = t.run_stage(Stage::FinalConfiguration, &no_cancel(), &mut |_| {});
            let failures = t.rollback();
            let link_still_there = sys::fs::is_reparse_point(&dir.join("media"));
            let _ = std::fs::remove_dir(dir.join("media"));
            assert_eq!(r.map_err(|e| e.kind), Err(ErrorKind::Unsafe), "completed with a link to another location inside the folder");
            assert!(failures.is_empty(), "{failures:?}");
            assert!(link_still_there, "the link is someone else's: reported, not removed");
            assert_eq!(std::fs::read(elsewhere.join("keep.txt")).unwrap(), b"precious", "nothing went through the link");
            assert!(!dir.join("VoltGet.exe").exists());
            nothing_registered(sys);
        }

        /// A file keeps the permissions it was created with when it is moved:
        /// one staged where Everyone may write would stay writable in place.
        #[test]
        fn every_file_and_folder_placed_is_administrators_own_by_its_own_permissions() {
            let (sb, lock) = locked("f4-own");
            let sys = sb.sys();
            let bytes = fixture_payload("f4-own", "1.0.0");
            let p = Payload::parse(&bytes).unwrap();
            let dir = sb.root.join(r"Apps\VoltGet");
            let mut t = Txn::begin(sys, &p, machine(&dir), Some(Side::Install)).unwrap();
            let mut loosened = false;
            let r = drive(&mut t, |step| {
                if matches!(step.op, Op::PlaceFile { .. }) && !loosened {
                    // The staging folder lets Everyone write, and so does
                    // every file made in it from now on.
                    acl::set_dacl(&work_dir(&dir).join("new"), "D:P(A;OICI;FA;;;WD)").unwrap();
                    loosened = true;
                }
            });
            let mut loose = Vec::new();
            if r.is_ok() {
                let mut placed: Vec<PathBuf> = p.manifest.files.iter().map(|f| dir.join(f.path.replace('/', "\\"))).collect();
                placed.extend([dir.join("extension"), dir.join(r"extension\icons"), dir.join(names::RECORD), dir.clone()]);
                for path in placed {
                    if !lock.trusted(&path) {
                        loose.push(format!("{}: {:?}", path.display(), acl::owner_and_dacl(&path)));
                    }
                }
            }
            let failures = t.rollback();
            assert!(loosened);
            r.expect("an install whose files are put right as they are placed completes");
            assert!(loose.is_empty(), "placed, and still writable by Everyone: {loose:#?}");
            assert!(failures.is_empty(), "{failures:?}");
            assert!(!sb.root.join("Apps").exists());
        }

        #[test]
        fn a_placed_file_others_can_write_fails_verification() {
            let (sb, _) = locked("f4-verify-acl");
            let sys = sb.sys();
            let bytes = fixture_payload("f4-verify-acl", "1.0.0");
            let p = Payload::parse(&bytes).unwrap();
            let dir = sb.root.join(r"Apps\VoltGet");
            let mut t = Txn::begin(sys, &p, machine(&dir), Some(Side::Install)).unwrap();
            for s in [Stage::CoreEngine, Stage::NetworkLayer, Stage::BrowserIntegration, Stage::SystemIntegration] {
                t.run_stage(s, &no_cancel(), &mut |_| {}).unwrap();
            }
            // Same bytes, same hash: only its permissions changed.
            acl::set_dacl(&dir.join("VoltGet.exe"), "D:P(A;;FA;;;WD)").unwrap();
            let r = t.run_stage(Stage::FinalConfiguration, &no_cancel(), &mut |_| {});
            let failures = t.rollback();
            assert_eq!(r.map_err(|e| e.kind), Err(ErrorKind::Unsafe), "a program every user runs was left writable by Everyone");
            assert!(failures.is_empty(), "{failures:?}");
            assert!(!sb.root.join("Apps").exists());
            nothing_registered(sys);
        }

        /// An update in place keeps what an administrator keeps in the
        /// folder, and refuses what is there and is not Administrators' own.
        #[test]
        fn an_update_in_place_keeps_an_administrators_files_and_refuses_anyone_elses() {
            let (sb, lock) = locked("f4-update");
            let sys = sb.sys();
            let v1 = fixture_payload("f4-update-v1", "1.0.0");
            let p1 = Payload::parse(&v1).unwrap();
            let dir = sb.root.join(r"Apps\VoltGet");
            let mut t = Txn::begin(sys, &p1, machine(&dir), Some(Side::Install)).unwrap();
            t.run_all(&no_cancel(), &mut |_| {}).unwrap();
            t.commit().unwrap();
            // Made inside the locked folder: by an administrator, then.
            let notes = dir.join("site-notes.txt");
            std::fs::write(&notes, b"the administrator's").unwrap();
            assert!(lock.trusted(&notes), "{:?}", acl::owner_and_dacl(&notes));

            let d = scratch("f4-update-v2-src");
            crate::payload::tests::fixture_dir(&d);
            std::fs::write(d.join("VoltGet.exe"), b"MZ app v2").unwrap();
            let v2 = crate::payload::pack(&d, "2.0.0", 3).unwrap();
            std::fs::remove_dir_all(&d).unwrap();
            let p2 = Payload::parse(&v2).unwrap();
            let mut t = Txn::begin(sys, &p2, machine(&dir), Some(Side::Install)).unwrap();
            t.run_all(&no_cancel(), &mut |_| {}).expect("an update beside an administrator's own file");
            t.commit().unwrap();
            assert_eq!(std::fs::read(dir.join("VoltGet.exe")).unwrap(), b"MZ app v2");
            assert_eq!(std::fs::read(&notes).unwrap(), b"the administrator's");

            // The same file, now writable by Everyone: whoever can write it
            // could have put it there.
            acl::set_dacl(&notes, "D:P(A;;FA;;;WD)").unwrap();
            let mut t = Txn::begin(sys, &p2, machine(&dir), Some(Side::Install)).unwrap();
            let r = t.run_stage(Stage::CoreEngine, &no_cancel(), &mut |_| {});
            let failures = t.rollback();
            assert_eq!(r.map_err(|e| e.kind), Err(ErrorKind::Unsafe), "updated a folder holding a file that is not Administrators' own");
            assert!(failures.is_empty(), "{failures:?}");
            assert_eq!(std::fs::read(dir.join("VoltGet.exe")).unwrap(), b"MZ app v2", "the installed version is as it was");
            assert_eq!(std::fs::read(&notes).unwrap(), b"the administrator's");
            assert_eq!(sys.reg.get(Hive::Machine, names::UNINSTALL_KEY, "DisplayVersion"), Some(RegValue::Sz("2.0.0".into())));
        }
    }
}
