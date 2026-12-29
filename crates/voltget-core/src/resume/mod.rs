// SPDX-License-Identifier: AGPL-3.0-only
//! Crash-safe resume state.
//!
//! After a crash, a kill, a power loss or a Windows restart, VoltGet must know
//! *exactly* which byte ranges are safely on disk. Getting this wrong in the
//! optimistic direction is the worst failure mode in a download manager: the
//! file looks complete, nothing errors, and the corruption is discovered later
//! by whatever tries to use it.
//!
//! Rules enforced here:
//!
//! * **The manifest is written atomically.** Temp file, `sync_data`, rename. A
//!   crash during a save leaves either the old manifest or the new one, never a
//!   half-written one. The 2.0.0 sidecar was written with a plain
//!   `writeFileSync` whose errors were swallowed by an empty `catch`.
//! * **A manifest is only as good as its self-consistency.** The byte total is
//!   stored redundantly and cross-checked against the range set on load; a
//!   disagreement means the file is not trustworthy and is rejected.
//! * **A corrupt manifest never silently means "start over".** The previous good
//!   copy is kept as a sidecar and tried next. Only if both are unusable does
//!   the caller get an error to surface — the old store returned an empty object
//!   on a parse failure, silently discarding the user's whole download history.
//! * **The caller must sync the data file before saving.** Recording a range as
//!   committed while its bytes are still in the page cache is exactly the lie
//!   this module exists to prevent.
//!
//! # What a crash of VoltGet alone may keep
//!
//! The manifest trails the transfer by one checkpoint (an `fsync` of the data
//! file, every ten seconds by default, by time only), so a crash used to cost everything
//! written since: megabytes, at speed. But only a crash of *Windows* (power
//! loss, a blue screen) can lose a write the operating system has accepted.
//! When only VoltGet dies, every acknowledged write is still in the system
//! cache and reaches the file.
//!
//! So beside the manifest there is a **written journal**
//! ([`ResumeStore::save_written`]): the ranges written so far, saved often and
//! without an `fsync`, stamped with this boot of Windows ([`BootStamp`]). It is
//! used only when it names the same download and Windows has not started
//! again since it was written; after a restart it is ignored, and only the
//! manifest's `fsync`ed ranges are believed. It can add progress, never
//! replace the manifest's, and a journal that cannot be read is ignored.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::probe::ResourceIdentity;
use crate::scheduler::{ByteRange, RangeSet};
use crate::{Error, Result};

/// Bump when the on-disk shape changes incompatibly.
pub const FORMAT_VERSION: u32 = 1;

/// Suffix appended to the destination path for the manifest.
pub const MANIFEST_SUFFIX: &str = ".voltget-resume.json";
const TEMP_SUFFIX: &str = ".voltget-resume.tmp";
const BACKUP_SUFFIX: &str = ".voltget-resume.bak";

/// Suffix of the written journal (see the module notes).
pub const WRITTEN_SUFFIX: &str = ".voltget-resume.written.json";
const WRITTEN_TEMP_SUFFIX: &str = ".voltget-resume.written.tmp";

/// Which boot of Windows something happened in.
///
/// `boot_id` is the counter Windows raises at every start
/// (`...\Memory Management\PrefetchParameters\BootId`); `boot_unix_ms` is when
/// this boot began, from the wall clock less the time since boot. Two stamps
/// are the same boot when both counters are read and equal and the start
/// times agree within an hour (a restored registry or a clock set by hours is
/// taken as a restart); without a counter, when the start times agree within
/// ten seconds. Any doubt answers "another boot", which only costs the
/// journal's extra progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootStamp {
    pub boot_id: Option<u32>,
    pub boot_unix_ms: u64,
}

impl BootStamp {
    const START_AGREES_WITH_ID_MS: u64 = 60 * 60 * 1000;
    const START_AGREES_MS: u64 = 10_000;

    /// This boot, if it can be told.
    pub fn current() -> Option<Self> {
        Some(Self { boot_id: boot_id(), boot_unix_ms: boot_unix_ms()? })
    }

    pub fn same_boot(&self, other: &Self) -> bool {
        let apart = self.boot_unix_ms.abs_diff(other.boot_unix_ms);
        match (self.boot_id, other.boot_id) {
            (Some(a), Some(b)) => a == b && apart <= Self::START_AGREES_WITH_ID_MS,
            _ => apart <= Self::START_AGREES_MS,
        }
    }
}

#[cfg(windows)]
fn boot_id() -> Option<u32> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD};
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let key = wide(r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management\PrefetchParameters");
    let name = wide("BootId");
    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: both strings are NUL-terminated and outlive the call; the
    // buffer is a u32 and `size` says so.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut value as *mut u32).cast(),
            &mut size,
        )
    };
    (rc == 0).then_some(value)
}

/// Linux: the kernel's id of this boot (`/proc/sys/kernel/random/boot_id`,
/// a UUID made at every start), folded to the counter's size. Two boots
/// with one folded id are told apart by their start times, as on Windows.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn boot_id() -> Option<u32> {
    boot_id_of(&std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?)
}

/// A boot UUID folded to 32 bits: its four words XORed. `None` for anything
/// that is not a UUID.
#[cfg(any(target_os = "linux", target_os = "android", test))]
fn boot_id_of(uuid: &str) -> Option<u32> {
    let hex: String = uuid.trim().chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 || !hex.is_ascii() {
        return None;
    }
    let mut folded = 0u32;
    for word in 0..4 {
        folded ^= u32::from_str_radix(&hex[word * 8..word * 8 + 8], 16).ok()?;
    }
    Some(folded)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
fn boot_id() -> Option<u32> {
    None
}

#[cfg(windows)]
fn boot_unix_ms() -> Option<u64> {
    // SAFETY: no arguments; milliseconds since this boot, sleep included.
    let up = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64;
    now.checked_sub(up)
}

/// Linux: the wall clock less the time since boot, sleep included
/// (`CLOCK_BOOTTIME`), as on Windows.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn boot_unix_ms() -> Option<u64> {
    let mut up = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: one timespec out; the result is checked.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut up) } != 0 {
        return None;
    }
    let up_ms = u64::try_from(up.tv_sec).ok()?.checked_mul(1000)?.checked_add(u64::try_from(up.tv_nsec).ok()? / 1_000_000)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64;
    now.checked_sub(up_ms)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
fn boot_unix_ms() -> Option<u64> {
    None
}

/// The written journal's contents.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct WrittenJournal {
    format_version: u32,
    download_id: String,
    source_url: String,
    boot: BootStamp,
    written: RangeSet,
    bytes_written: u64,
    /// What of `written` mirrors wrote: provenance kept across a crash.
    #[serde(default, skip_serializing_if = "RangeSet::is_empty")]
    mirror_written: RangeSet,
    /// Written after a failed digest check let the mirrors' bytes go. A
    /// journal from before that is never applied to a manifest after it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    mirrors_refused: bool,
    /// Written after an inconsistent source let every byte go
    /// ([`ResumeManifest::single_stream`]). A journal from before that is
    /// never applied to a manifest after it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    single_stream: bool,
    /// The manifest's [`ResumeManifest::inconsistent_restarts`] when this was
    /// written. Applied only to a manifest on the same rung: a journal from
    /// before any rollback (the first one leaves `single_stream` false) would
    /// bring back bytes of another version.
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    inconsistent_restarts: u8,
    /// The claims of what was written, as of `written` (ENG-062).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blocks: Option<crate::integrity::BlockRecord>,
}

fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

/// Everything needed to continue a download in a new process.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeManifest {
    pub format_version: u32,
    /// Stable id for this download across restarts.
    pub download_id: String,
    /// The URL the user originally gave us.
    pub source_url: String,
    /// Identity captured at probe time, including the final (post-redirect) URL
    /// and the validator that authorises resuming.
    pub identity: ResourceIdentity,
    pub destination: PathBuf,
    /// Byte ranges proven to be on disk.
    pub committed: RangeSet,
    /// Redundant copy of `committed.total_bytes()`, cross-checked on load.
    pub bytes_committed: u64,
    pub created_at_unix: u64,
    pub updated_at_unix: u64,
    /// The part of `committed` mirrors wrote (`session::Mirror`): what a
    /// failed digest check lets go of, so only that is fetched again. Ranges
    /// only: never a mirror's address or validator.
    #[serde(default, skip_serializing_if = "RangeSet::is_empty")]
    pub mirror_written: RangeSet,
    /// The digest check failed after mirrors had written: this download takes
    /// nothing more from mirrors.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mirrors_refused: bool,
    /// The download's own source served more than one version of the file
    /// under one identity (`Error::InconsistentSource`) a second time: every
    /// byte was let go, and this download is fetched as one stream from then
    /// on, one response being one version (the first time, it is fetched
    /// segmented again: `inconsistent_restarts`). An earlier build reading it
    /// ignores it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub single_stream: bool,
    /// How many times this download's source was found serving two versions
    /// and every byte was let go (the Hybrid Integrity Guard's ladder: the
    /// first restart is segmented, the second one stream, the third stops).
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub inconsistent_restarts: u8,
    /// The file this download became, recorded just before the part takes
    /// its name (ENG-061). A crash between that and clearing this manifest
    /// left a finished file and a manifest still describing a download: the
    /// next start found no part, started over and finished beside it as
    /// `name (1)`. With this it recognises its own file and is done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<PublishedFile>,
    /// What was written where, block by block, as of `committed`
    /// (ENG-062, [`crate::integrity`]): every committed block is checked
    /// against it before a resume trusts it. Absent in a manifest an earlier
    /// build wrote, which this one reads as before; an earlier build reading
    /// one with it ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks: Option<crate::integrity::BlockRecord>,
}

/// A file VoltGet wrote, by what says later that a file is still that one:
/// never its name (the name it ends up under may be a numbered one, and an
/// unrelated file of the same name is not this one), never its name and
/// length together (another file can have both), and never its modification
/// time, which Android's media store changes by itself (B-41).
///
/// Where the file system keeps a file's id for its life
/// ([`crate::file_id::lasting`]), that id is the answer. Anywhere else (FAT,
/// exFAT, shares, Android's shared storage) it is what the file holds: a
/// digest of its length and of windows spread over it, or of all of it when
/// it is small ([`sample`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedFile {
    pub volume: u64,
    /// The file id, in hex (128 bits on ReFS). `0`: the file system gave none.
    pub id: String,
    /// Its length. Not looked at while `growing`.
    pub len: u64,
    /// When it was made, by the file system's own record, on Linux: an inode
    /// number is another file's once this one is gone, and Linux may number
    /// the volume anew at the next start. 0 when there is none, on Windows
    /// (its ids need none), and in a record an earlier build wrote.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub created: i64,
    /// What it holds ([`sample`]), where its id does not last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample: Option<String>,
    /// Recorded while it was still being written: its length and what it
    /// holds were not settled, so only its id speaks for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub growing: bool,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// Windows of a file [`sample`] reads, and how long each is.
const SAMPLE_WINDOWS: u64 = 16;
const SAMPLE_WINDOW: u64 = 16 * 1024;

/// A digest of what the file at `path` holds: SHA-256 over its length and 16
/// windows of 16 KiB spread evenly from its first byte to its last, or over
/// every byte of a file no longer than those together. Reads at most 256 KiB.
pub fn sample(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Seek, SeekFrom};
    let mut f = crate::disk::no_follow(std::fs::OpenOptions::new().read(true)).open(path)?;
    let len = f.metadata()?.len();
    let mut h = Sha256::new();
    h.update(len.to_le_bytes());
    if len <= SAMPLE_WINDOWS * SAMPLE_WINDOW {
        let mut all = Vec::with_capacity(len as usize);
        f.read_to_end(&mut all)?;
        h.update(&all);
    } else {
        let mut window = vec![0u8; SAMPLE_WINDOW as usize];
        let last = len - SAMPLE_WINDOW;
        for n in 0..SAMPLE_WINDOWS {
            // u128: `last * n` passes 64 bits only for a file no disk holds,
            // but it costs nothing to be exact.
            f.seek(SeekFrom::Start((u128::from(last) * u128::from(n) / u128::from(SAMPLE_WINDOWS - 1)) as u64))?;
            f.read_exact(&mut window)?;
            h.update(&window);
        }
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

impl PublishedFile {
    /// What the finished file at `path` is. `None` when it is not a regular
    /// file, or nothing about it could be read. Blocks: it may read the file.
    pub fn of(path: &Path) -> Option<Self> {
        Self::record(path, false)
    }

    /// What the file at `path` is while it is still being written: its id
    /// alone. `None` where an id does not stay with its file
    /// ([`crate::file_id::lasting`]): nothing can say it then until the file
    /// is no longer written to.
    pub fn growing(path: &Path) -> Option<Self> {
        let id = crate::file_id::of(path).ok().filter(|f| f.id != 0)?;
        crate::file_id::lasting(path, &id).then(|| Self::record(path, true)).flatten()
    }

    fn record(path: &Path, growing: bool) -> Option<Self> {
        let meta = std::fs::symlink_metadata(path).ok().filter(|m| m.is_file())?;
        let id = crate::file_id::of(path).ok().filter(|f| f.id != 0);
        let lasting = id.as_ref().is_some_and(|f| crate::file_id::lasting(path, f));
        // An id that does not last says nothing later: without a sample there
        // is no record.
        let sample = if lasting || growing { None } else { Some(sample(path).ok()?) };
        Some(Self {
            volume: id.as_ref().map_or(0, |f| f.volume),
            id: format!("{:x}", id.as_ref().map_or(0, |f| f.id)),
            len: if growing { 0 } else { meta.len() },
            created: if cfg!(windows) { 0 } else { id.as_ref().map_or(0, |f| f.created) },
            sample,
            growing,
        })
    }

    /// Whether the file at `path` is this file. Never what a link there leads
    /// to. Blocks: it may read the file.
    pub fn is(&self, path: &Path) -> bool {
        let Ok(meta) = std::fs::symlink_metadata(path) else { return false };
        if !meta.is_file() || (!self.growing && meta.len() != self.len) {
            return false;
        }
        if let Some(held) = &self.sample {
            return sample(path).is_ok_and(|now| now == *held);
        }
        let Ok(now) = crate::file_id::of(path) else { return false };
        if now.id == 0 || format!("{:x}", now.id) != self.id {
            return false;
        }
        // The same id on another volume is another file; but Linux numbers
        // volumes as it finds them, and there the birth time says it.
        let born_with_it = self.created != 0 && now.created == self.created;
        if self.created != 0 && !born_with_it {
            return false;
        }
        now.volume == self.volume || born_with_it || (self.growing && !cfg!(windows))
    }
}

impl ResumeManifest {
    pub fn new(
        download_id: impl Into<String>,
        source_url: impl Into<String>,
        identity: ResourceIdentity,
        destination: PathBuf,
    ) -> Self {
        let now = unix_now();
        Self {
            format_version: FORMAT_VERSION,
            download_id: download_id.into(),
            source_url: source_url.into(),
            identity,
            destination,
            committed: RangeSet::new(),
            bytes_committed: 0,
            created_at_unix: now,
            updated_at_unix: now,
            mirror_written: RangeSet::new(),
            mirrors_refused: false,
            single_stream: false,
            inconsistent_restarts: 0,
            published: None,
            blocks: None,
        }
    }

    /// Replace the committed set and refresh the derived fields.
    pub fn set_committed(&mut self, committed: RangeSet) {
        self.bytes_committed = committed.total_bytes();
        self.committed = committed;
        self.updated_at_unix = unix_now();
    }

    /// Reject a manifest that does not agree with itself.
    ///
    /// Any of these means the file was truncated, hand-edited, or produced by a
    /// buggy writer — none of which we can safely resume from.
    fn validate(&self) -> Result<()> {
        if self.format_version > FORMAT_VERSION {
            return Err(Error::ResumeVersion {
                found: self.format_version,
                supported: FORMAT_VERSION,
            });
        }
        let actual = self.committed.total_bytes();
        if actual != self.bytes_committed {
            return Err(Error::ResumeCorrupt(format!(
                "manifest claims {} committed bytes but its ranges total {}",
                self.bytes_committed, actual
            )));
        }
        if self.identity.size == 0 && !self.committed.is_empty() {
            return Err(Error::ResumeCorrupt(
                "manifest records progress for a zero-length resource".into(),
            ));
        }
        if let Some(last) = self.committed.iter().last() {
            if last.end > self.identity.size {
                return Err(Error::ResumeCorrupt(format!(
                    "manifest commits byte {} but the resource is {} bytes",
                    last.end, self.identity.size
                )));
            }
        }
        Ok(())
    }

    pub fn is_complete(&self) -> bool {
        self.identity.size > 0
            && self
                .committed
                .covers(&ByteRange::new(0, self.identity.size))
    }
}

/// Paths used for one download's manifest.
#[derive(Debug, Clone)]
pub struct ResumeStore {
    main: PathBuf,
    temp: PathBuf,
    backup: PathBuf,
    written: PathBuf,
    written_temp: PathBuf,
}

impl ResumeStore {
    /// Derive manifest paths from the destination file path.
    pub fn for_destination(destination: impl AsRef<Path>) -> Self {
        let d = destination.as_ref();
        let base = d.as_os_str().to_string_lossy().into_owned();
        Self {
            main: PathBuf::from(format!("{base}{MANIFEST_SUFFIX}")),
            temp: PathBuf::from(format!("{base}{TEMP_SUFFIX}")),
            backup: PathBuf::from(format!("{base}{BACKUP_SUFFIX}")),
            written: PathBuf::from(format!("{base}{WRITTEN_SUFFIX}")),
            written_temp: PathBuf::from(format!("{base}{WRITTEN_TEMP_SUFFIX}")),
        }
    }

    /// A staged download's store: fixed names in its own metadata folder in
    /// the app's data (see [`crate::storage`]), nothing beside the
    /// destination.
    pub fn in_dir(dir: impl AsRef<Path>) -> Self {
        use crate::storage::{META_BACKUP, META_MANIFEST, META_TEMP, META_WRITTEN, META_WRITTEN_TEMP};
        let d = dir.as_ref();
        Self {
            main: d.join(META_MANIFEST),
            temp: d.join(META_TEMP),
            backup: d.join(META_BACKUP),
            written: d.join(META_WRITTEN),
            written_temp: d.join(META_WRITTEN_TEMP),
        }
    }

    /// The manifest's backup copy.
    pub fn backup_path(&self) -> &Path {
        &self.backup
    }

    /// The written journal.
    pub fn written_path(&self) -> &Path {
        &self.written
    }

    pub fn manifest_path(&self) -> &Path {
        &self.main
    }

    /// Every file this store may have written for its destination: the
    /// manifest, the temporary copy a save goes through, the backup, and the
    /// written journal and its temporary copy. [`Self::clear`] removes
    /// exactly these, and a test that owns the destination can remove them
    /// the same way.
    pub fn written_paths(&self) -> [&Path; 5] {
        [&self.main, &self.temp, &self.backup, &self.written, &self.written_temp]
    }

    /// Record the ranges written so far, for this boot of Windows only (see
    /// the module notes). No `fsync`: it answers for a crash of VoltGet, not
    /// of Windows. Saved atomically (a temporary copy, then a rename), so a
    /// crash mid-save leaves the previous journal or none.
    pub async fn save_written(&self, manifest: &ResumeManifest, written: &RangeSet, boot: BootStamp) -> Result<()> {
        self.save_written_from(manifest, written, &RangeSet::new(), boot).await
    }

    /// [`Self::save_written`], with what of `written` mirrors wrote.
    pub async fn save_written_from(&self, manifest: &ResumeManifest, written: &RangeSet, mirror_written: &RangeSet, boot: BootStamp) -> Result<()> {
        let journal = WrittenJournal {
            format_version: FORMAT_VERSION,
            download_id: manifest.download_id.clone(),
            source_url: manifest.source_url.clone(),
            boot,
            bytes_written: written.total_bytes(),
            written: written.clone(),
            mirror_written: mirror_written.clone(),
            mirrors_refused: manifest.mirrors_refused,
            single_stream: manifest.single_stream,
            inconsistent_restarts: manifest.inconsistent_restarts,
            blocks: manifest.blocks.clone(),
        };
        let json = serde_json::to_vec(&journal).map_err(|e| Error::Other(format!("serialising the written journal: {e}")))?;
        let (temp, path) = (self.written_temp.clone(), self.written.clone());
        tokio::task::spawn_blocking(move || -> Result<()> {
            write_temp(&temp, &json, false).map_err(crate::error::storage(0))?;
            std::fs::rename(&temp, &path).map_err(crate::error::storage(0))?;
            Ok(())
        })
        .await
        .map_err(|e| Error::Other(format!("written journal task panicked: {e}")))?
    }

    /// [`Self::load`], with the written journal's ranges added when it belongs
    /// to the same download and Windows has not started again since it was
    /// written (`boot`, normally [`BootStamp::current`]). The manifest returned
    /// then commits the union. Anything else about the journal (missing,
    /// unreadable, another download, another boot, inconsistent, past the end
    /// of the resource) leaves the manifest as it was.
    pub async fn load_with_written(&self, boot: Option<BootStamp>) -> Result<Option<ResumeManifest>> {
        let Some(mut manifest) = self.load().await? else { return Ok(None) };
        let Some(boot) = boot else { return Ok(Some(manifest)) };
        let path = self.written.clone();
        let journal = tokio::task::spawn_blocking(move || -> Option<WrittenJournal> {
            let bytes = read_resume_file(&path).ok()?;
            serde_json::from_slice(&bytes).ok()
        })
        .await
        .ok()
        .flatten();
        let Some(mut j) = journal else { return Ok(Some(manifest)) };
        // Untrusted, like the manifest: canonical before anything is checked,
        // so the last range really is the one that ends last and no byte is
        // counted twice.
        j.written = RangeSet::from_unsorted(j.written.iter().copied().collect());
        let usable = j.format_version <= FORMAT_VERSION
            && j.download_id == manifest.download_id
            && j.source_url == manifest.source_url
            && j.written.total_bytes() == j.bytes_written
            && j.written.iter().last().is_none_or(|r| r.end <= manifest.identity.size)
            && j.boot.same_boot(&boot)
            // A journal from before a failed digest check let the mirrors'
            // bytes go would bring them back: never applied after it.
            && (j.mirrors_refused || !manifest.mirrors_refused)
            // Nor one from before an inconsistent source let every byte go:
            // it would bring back bytes of another version.
            && (j.single_stream || !manifest.single_stream)
            // Any rollback, the first included (still segmented): only a
            // journal written on the manifest's own rung applies.
            && j.inconsistent_restarts == manifest.inconsistent_restarts;
        if !usable {
            tracing::debug!("the written journal does not apply; resuming from the manifest alone");
            return Ok(Some(manifest));
        }
        let before = manifest.bytes_committed;
        let mut all = manifest.committed.clone();
        for r in j.written.iter() {
            all.insert(*r);
        }
        manifest.set_committed(all);
        // Provenance comes back with the bytes: what mirrors wrote stays
        // known as theirs.
        for r in j.mirror_written.iter() {
            manifest.mirror_written.insert(*r);
        }
        // And what was written there: the journal's claims are the later
        // ones, the manifest's still hold for what was not written since.
        if let Some(later) = j.blocks.as_ref().and_then(|b| crate::integrity::BlockBook::from_record(b, manifest.identity.size)) {
            let mut all = manifest.blocks.as_ref().and_then(|b| crate::integrity::BlockBook::from_record(b, manifest.identity.size)).unwrap_or_else(|| crate::integrity::BlockBook::new(manifest.identity.size));
            all.merge(&later);
            manifest.blocks = Some(all.to_record());
        }
        if manifest.bytes_committed > before {
            tracing::info!(
                recovered = manifest.bytes_committed - before,
                "resuming with bytes written after the last checkpoint (VoltGet stopped, Windows did not)"
            );
        }
        Ok(Some(manifest))
    }

    /// Persist atomically.
    ///
    /// The caller is responsible for having synced the *data* file first —
    /// see the module docs.
    pub async fn save(&self, manifest: &ResumeManifest) -> Result<()> {
        let (store, manifest) = (self.clone(), manifest.clone());
        tokio::task::spawn_blocking(move || store.save_now(&manifest))
            .await
            .map_err(|e| Error::Other(format!("resume save task panicked: {e}")))?
    }

    /// [`Self::save`] on this thread, for work that is off the async threads
    /// already.
    pub fn save_now(&self, manifest: &ResumeManifest) -> Result<()> {
        let json = serde_json::to_vec_pretty(manifest)
            .map_err(|e| Error::Other(format!("serialising resume manifest: {e}")))?;
        let (temp, main, backup) = (&self.temp, &self.main, &self.backup);
        {
            // 1. Write the new manifest beside the old one. Synced: durability
            // before the rename, or the rename could publish a file whose
            // contents never reached the disk.
            write_temp(temp, &json, true).map_err(crate::error::storage(0))?;
            // 2. Keep the previous good copy for recovery.
            if main.exists() {
                // A failure here is not fatal: we would rather publish the new
                // manifest without a backup than fail the save outright.
                if let Err(e) = std::fs::rename(main, backup) {
                    tracing::warn!(error = %e, "could not rotate resume backup");
                }
            }
            // 3. Publish. Rename is atomic on NTFS; the flush makes the new
            // name durable before the data it vouches for is trusted
            // (ENG-060).
            std::fs::rename(temp, main).map_err(crate::error::storage(0))?;
            if let Some(dir) = main.parent() {
                crate::disk::sync_dir(dir);
            }
            #[cfg(feature = "test-session-hooks")]
            {
                crate::session::test_hooks::note_bytes(main, crate::session::test_hooks::CheckpointBytes::Published(manifest.bytes_committed));
                crate::session::test_hooks::note(main, crate::session::test_hooks::CheckpointEvent::ManifestSaved);
            }
        }
        Ok(())
    }

    /// Load the manifest, falling back to the backup if the main copy is bad.
    ///
    /// `Ok(None)` means "no manifest exists" (a fresh download).
    /// `Err` means "a manifest exists but cannot be trusted" — which the caller
    /// must surface rather than silently restart the download.
    pub async fn load(&self) -> Result<Option<ResumeManifest>> {
        let main = self.main.clone();
        let backup = self.backup.clone();

        tokio::task::spawn_blocking(move || -> Result<Option<ResumeManifest>> {
            let main_err = match read_manifest(&main) {
                Ok(Some(m)) => return Ok(Some(m)),
                Ok(None) => None,
                Err(e) => Some(e),
            };

            match read_manifest(&backup) {
                Ok(Some(m)) => {
                    tracing::warn!(
                        "main resume manifest unusable; recovered from backup at {}",
                        backup.display()
                    );
                    Ok(Some(m))
                }
                Ok(None) => match main_err {
                    // Main was corrupt and there is no backup: the caller must
                    // decide, we do not silently discard progress.
                    Some(e) => Err(e),
                    None => Ok(None),
                },
                Err(backup_err) => Err(main_err.unwrap_or(backup_err)),
            }
        })
        .await
        .map_err(|e| Error::Other(format!("resume load task panicked: {e}")))?
    }

    /// Forget the written journal: what it records may no longer be
    /// committed (a failed digest check let it go).
    pub async fn discard_written(&self) {
        for p in [self.written.clone(), self.written_temp.clone()] {
            let _ = tokio::fs::remove_file(p).await;
        }
    }

    /// Remove all manifest files. Called once the download is verified complete.
    pub async fn clear(&self) -> Result<()> {
        for p in self.written_paths().map(Path::to_path_buf) {
            let _ = tokio::fs::remove_file(p).await;
        }
        Ok(())
    }
}

/// Write a resume file's temporary copy (manifest or written journal) before
/// it is renamed into place (F2 item 4, N1).
///
/// Linux: never through a link planted at its name (`O_NOFOLLOW`), and made
/// anew each time (`O_CREAT|O_EXCL`, mode 0600: only this user reads what a
/// download's state says). A copy a crash left behind, or a link in its
/// place, is removed first: `unlink` removes the name, never what a link
/// points at. Elsewhere: created or truncated as before.
fn write_temp(temp: &Path, bytes: &[u8], sync: bool) -> std::io::Result<()> {
    use std::io::Write;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let mut f = {
        use std::os::unix::fs::OpenOptionsExt;
        let open = || crate::disk::no_follow(std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600)).open(temp);
        match open() {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                std::fs::remove_file(temp)?;
                open()?
            }
            other => other?,
        }
    };
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let mut f = std::fs::File::create(temp)?;
    f.write_all(bytes)?;
    if sync {
        f.sync_all()?;
    }
    Ok(())
}

/// Read a resume file whole. Linux: never through a link at its name
/// (`O_NOFOLLOW`): a link there is an error, as a damaged file is, and the
/// caller does not trust it.
fn read_resume_file(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut f = crate::disk::no_follow(std::fs::OpenOptions::new().read(true)).open(path)?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn read_manifest(path: &Path) -> Result<Option<ResumeManifest>> {
    let bytes = match read_resume_file(path) {
        Ok(b) => b,
        // A file where one of its folders should be: nothing is there either
        // (Windows says "path not found" for it, Linux ENOTDIR).
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(None),
        // This computer's own file, never the network (N-DISK-06).
        Err(e) => return Err(crate::error::storage(0)(e)),
    };
    // An empty file is the signature of a crash between create and write.
    if bytes.is_empty() {
        return Err(Error::ResumeCorrupt(format!(
            "{} is empty (interrupted write)",
            path.display()
        )));
    }
    let mut manifest: ResumeManifest = serde_json::from_slice(&bytes)
        .map_err(|e| Error::ResumeCorrupt(format!("{}: {e}", path.display())))?;
    // Canonical before it is validated: unsorted or overlapping ranges would
    // otherwise pass the end-of-file and byte-total checks on their face. A
    // manifest this build wrote is canonical already and does not change; a
    // tampered one then fails its byte total.
    manifest.committed = RangeSet::from_unsorted(manifest.committed.iter().copied().collect());
    // The mirrors' share too: after a failed digest it is taken out of what
    // is kept, and an inverted or overlapping range there would put back
    // bytes that were never written. Empty and inverted ranges are dropped.
    manifest.mirror_written = RangeSet::from_unsorted(manifest.mirror_written.iter().copied().collect());
    manifest.validate()?;
    Ok(Some(manifest))
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::Validator;

    fn tmpdir(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "voltget-resume-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn identity(size: u64) -> ResourceIdentity {
        ResourceIdentity {
            final_url: "https://example.com/f.bin".into(),
            size,
            validator: Validator::Strong("\"v1\"".into()),
            content_type: Some("application/octet-stream".into()),
            range_capable: true,
        }
    }

    fn manifest(size: u64, ranges: &[(u64, u64)]) -> ResumeManifest {
        let mut m = ResumeManifest::new(
            "dl-1",
            "https://example.com/f.bin",
            identity(size),
            PathBuf::from("f.bin"),
        );
        m.set_committed(RangeSet::from_unsorted(
            ranges.iter().map(|(a, b)| ByteRange::new(*a, *b)).collect(),
        ));
        m
    }

    /// F01: a file is told by what it is, never by its name and length.
    #[test]
    fn a_published_file_is_not_another_of_its_name_and_length() {
        let dir = tmpdir("published");
        let path = dir.join("a.bin");
        std::fs::write(&path, b"what was downloaded").unwrap();
        let mine = PublishedFile::of(&path).expect("something says which file this is");
        assert!(mine.is(&path));
        // Renamed: still it. Its time changed: still it (B-41).
        let renamed = dir.join("b.bin");
        std::fs::rename(&path, &renamed).unwrap();
        std::fs::File::options().write(true).open(&renamed).unwrap().set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
        assert!(mine.is(&renamed) && !mine.is(&path));
        // Another file of the same name and length.
        std::fs::write(&path, b"a person's own file").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), mine.len);
        assert!(!mine.is(&path));
        // By what it holds, where ids do not last (Android, exFAT, shares).
        let by_content = PublishedFile { volume: 9, id: "0".into(), len: mine.len, created: 0, sample: Some(sample(&renamed).unwrap()), growing: false };
        assert!(by_content.is(&renamed) && !by_content.is(&path));
        // Neither a folder nor nothing.
        assert!(PublishedFile::of(&dir).is_none() && PublishedFile::of(&dir.join("gone")).is_none());
        // Still being written: by its id alone.
        let growing = PublishedFile::growing(&renamed);
        if let Some(growing) = growing {
            std::fs::OpenOptions::new().append(true).open(&renamed).and_then(|mut f| std::io::Write::write_all(&mut f, b", and more")).unwrap();
            assert!(growing.is(&renamed) && !mine.is(&renamed) && !growing.is(&path));
        }
        // A record an earlier build wrote reads, and is written the same way.
        let old: PublishedFile = serde_json::from_str(r#"{"volume":1,"id":"2f","len":3}"#).unwrap();
        assert_eq!((old.created, old.sample.clone(), old.growing), (0, None, false));
        assert_eq!(serde_json::to_string(&old).unwrap(), r#"{"volume":1,"id":"2f","len":3}"#);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The windows of a sample cover both ends and the middle.
    #[test]
    fn a_sample_reads_from_the_first_byte_to_the_last() {
        let dir = tmpdir("sample");
        let path = dir.join("big.bin");
        let body: Vec<u8> = (0..1_000_003u32).map(|i| (i % 241) as u8).collect();
        std::fs::write(&path, &body).unwrap();
        let was = sample(&path).unwrap();
        for at in [0, 500_001, body.len() - 1] {
            let mut other = body.clone();
            other[at] ^= 1;
            std::fs::write(&path, &other).unwrap();
            if at != 500_001 {
                assert_ne!(sample(&path).unwrap(), was, "byte {at}");
            }
        }
        std::fs::write(&path, &body[..body.len() - 1]).unwrap();
        assert_ne!(sample(&path).unwrap(), was, "a shorter file");
        std::fs::write(&path, &body).unwrap();
        assert_eq!(sample(&path).unwrap(), was);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn round_trips_exact_ranges() {
        let dir = tmpdir("roundtrip");
        let dest = dir.join("f.bin");
        let store = ResumeStore::for_destination(&dest);

        let m = manifest(10_000, &[(0, 1000), (4000, 5000)]);
        store.save(&m).await.unwrap();

        let loaded = store.load().await.unwrap().unwrap();
        assert_eq!(loaded.committed.as_slice(), m.committed.as_slice());
        assert_eq!(loaded.bytes_committed, 2000);
        assert_eq!(loaded.identity.validator, Validator::Strong("\"v1\"".into()));
        assert!(!loaded.is_complete());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn absent_manifest_is_not_an_error() {
        let dir = tmpdir("absent");
        let store = ResumeStore::for_destination(dir.join("nothing.bin"));
        assert!(store.load().await.unwrap().is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn corrupt_manifest_recovers_from_backup() {
        let dir = tmpdir("backup");
        let dest = dir.join("f.bin");
        let store = ResumeStore::for_destination(&dest);

        // First good save.
        store.save(&manifest(10_000, &[(0, 1000)])).await.unwrap();
        // Second save rotates the first into .bak.
        store.save(&manifest(10_000, &[(0, 2000)])).await.unwrap();

        // Simulate a torn write of the current manifest.
        std::fs::write(store.manifest_path(), b"{ this is not json").unwrap();

        let loaded = store.load().await.unwrap().unwrap();
        // We fall back to the previous good state — losing 1000 bytes of
        // progress, never inventing any.
        assert_eq!(loaded.bytes_committed, 1000);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn corrupt_with_no_backup_is_surfaced_not_swallowed() {
        let dir = tmpdir("nobackup");
        let dest = dir.join("f.bin");
        let store = ResumeStore::for_destination(&dest);
        std::fs::write(store.manifest_path(), b"totally corrupt").unwrap();

        // The old engine returned an empty state here and silently dropped the
        // user's progress. This must be an error the caller can report.
        let err = store.load().await.unwrap_err();
        assert!(matches!(err, Error::ResumeCorrupt(_)));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn empty_manifest_file_is_treated_as_corrupt() {
        // The signature of a crash between file creation and the write.
        let dir = tmpdir("emptyfile");
        let store = ResumeStore::for_destination(dir.join("f.bin"));
        std::fs::write(store.manifest_path(), b"").unwrap();
        assert!(matches!(
            store.load().await.unwrap_err(),
            Error::ResumeCorrupt(_)
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn rejects_manifest_whose_total_disagrees_with_its_ranges() {
        let dir = tmpdir("inconsistent");
        let dest = dir.join("f.bin");
        let store = ResumeStore::for_destination(&dest);

        let mut m = manifest(10_000, &[(0, 1000)]);
        // Tamper: claim far more progress than the ranges support.
        m.bytes_committed = 9_999;
        let json = serde_json::to_vec(&m).unwrap();
        std::fs::write(store.manifest_path(), json).unwrap();

        let err = store.load().await.unwrap_err();
        assert!(matches!(err, Error::ResumeCorrupt(_)));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn rejects_manifest_committing_past_end_of_file() {
        let dir = tmpdir("pasteof");
        let dest = dir.join("f.bin");
        let store = ResumeStore::for_destination(&dest);

        let mut m = manifest(1_000, &[(0, 500)]);
        m.committed = RangeSet::from_unsorted(vec![ByteRange::new(0, 5_000)]);
        m.bytes_committed = 5_000;
        std::fs::write(store.manifest_path(), serde_json::to_vec(&m).unwrap()).unwrap();

        assert!(matches!(
            store.load().await.unwrap_err(),
            Error::ResumeCorrupt(_)
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn an_unsorted_manifest_cannot_hide_a_range_past_the_end() {
        let dir = tmpdir("unsorted");
        let store = ResumeStore::for_destination(dir.join("f.bin"));
        let mut m = manifest(1_000, &[(0, 100)]);
        m.committed = serde_json::from_value(serde_json::json!({ "ranges": [ { "start": 900, "end": 5000 }, { "start": 0, "end": 100 } ] })).unwrap();
        m.bytes_committed = 4_200;
        std::fs::write(store.manifest_path(), serde_json::to_vec(&m).unwrap()).unwrap();
        assert!(matches!(store.load().await.unwrap_err(), Error::ResumeCorrupt(_)));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Found by the final gate's fuzzing (50,000 cases): the mirrors' share was
    /// taken as written, so a damaged manifest could load an inverted or
    /// overlapping one. After a failed digest those ranges are taken out of
    /// what is kept, and an inverted one would put back bytes never written.
    #[tokio::test]
    async fn the_mirrors_share_loads_canonical_or_not_at_all() {
        let dir = tmpdir("mirror-written");
        let store = ResumeStore::for_destination(dir.join("f.bin"));
        let mut m = manifest(10_000, &[(0, 4096)]);
        m.mirror_written = serde_json::from_value(serde_json::json!({ "ranges": [ { "start": 11000, "end": 2000 }, { "start": 600, "end": 900 }, { "start": 0, "end": 700 } ] })).unwrap();
        std::fs::write(store.manifest_path(), serde_json::to_vec(&m).unwrap()).unwrap();
        let loaded = store.load().await.unwrap().unwrap();
        assert_eq!(loaded.mirror_written.as_slice(), &[ByteRange::new(0, 900)], "{:?}", loaded.mirror_written);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn rejects_a_newer_format_version() {
        let dir = tmpdir("version");
        let dest = dir.join("f.bin");
        let store = ResumeStore::for_destination(&dest);

        let mut m = manifest(1_000, &[(0, 500)]);
        m.format_version = FORMAT_VERSION + 7;
        std::fs::write(store.manifest_path(), serde_json::to_vec(&m).unwrap()).unwrap();

        // A future VoltGet's state must not be reinterpreted by an older one.
        match store.load().await.unwrap_err() {
            Error::ResumeVersion { found, supported } => {
                assert_eq!(found, FORMAT_VERSION + 7);
                assert_eq!(supported, FORMAT_VERSION);
            }
            other => panic!("expected a version error, got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A destination whose folder is really a file: no resume state there, on
    /// any system (Linux says ENOTDIR, which used to reach the user as a lost
    /// connection and be retried); one that cannot be read is storage.
    #[tokio::test]
    async fn a_file_where_the_folder_should_be_is_no_resume_state_and_never_the_network() {
        let dir = tmpdir("blocked");
        let blocker = dir.join("not-a-folder");
        std::fs::write(&blocker, b"x").unwrap();
        let store = ResumeStore::for_destination(&blocker.join("inside").join("f.bin"));
        assert!(store.load().await.unwrap().is_none());
        let store = ResumeStore::for_destination(&dir.join("g.bin"));
        std::fs::create_dir_all(store.manifest_path()).unwrap();
        let e = store.load().await.unwrap_err();
        assert!(matches!(e, Error::DiskWrite { .. }), "{e:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn no_temp_file_is_left_behind_after_a_save() {
        let dir = tmpdir("notemp");
        let dest = dir.join("f.bin");
        let store = ResumeStore::for_destination(&dest);
        store.save(&manifest(100, &[(0, 50)])).await.unwrap();
        assert!(!store.temp.exists(), "temp file must be renamed away");
        assert!(store.main.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Linux (F2 item 4, N1): a link planted at any resume file's name is
    /// never written or read through; what it points at is untouched, and
    /// the files a save makes are this user's alone (0600).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn a_link_at_a_resume_files_name_is_never_followed() {
        use std::os::unix::fs::{symlink, MetadataExt};
        let dir = tmpdir("nofollow");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"theirs").unwrap();
        let untouched = |why: &str| assert_eq!(std::fs::read(&victim).unwrap(), b"theirs", "{why}");
        let is_link = |p: &Path| std::fs::symlink_metadata(p).map(|m| m.file_type().is_symlink()).unwrap_or(false);
        let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().mode() & 0o7777;

        // The temporary copies: the link is replaced by a new file of ours,
        // which then takes the manifest's (or journal's) name.
        let store = ResumeStore::for_destination(dir.join("f.bin"));
        symlink(&victim, &store.temp).unwrap();
        let m = manifest(100, &[(0, 50)]);
        store.save(&m).await.unwrap();
        untouched("a link at the temporary manifest");
        assert!(!store.temp.exists() && !is_link(&store.temp));
        assert!(!is_link(&store.main));
        assert_eq!(mode(&store.main), 0o600);
        assert_eq!(store.load().await.unwrap().unwrap().bytes_committed, 50);
        symlink(&victim, &store.written_temp).unwrap();
        store.save_written(&m, &RangeSet::from_unsorted(vec![ByteRange::new(0, 80)]), boot(Some(1), 1_000)).await.unwrap();
        untouched("a link at the temporary journal");
        assert!(!is_link(&store.written));
        assert_eq!(mode(&store.written), 0o600);
        // A dangling link at the temporary name: nothing is made where it
        // points.
        let nowhere = dir.join("nothing-here");
        symlink(&nowhere, &store.temp).unwrap();
        store.save(&m).await.unwrap();
        assert!(!nowhere.exists());
        // A copy a crash left behind is replaced, not appended to.
        std::fs::write(&store.temp, b"left by a crash, and longer than the manifest it will hold, by far, really").unwrap();
        store.save(&m).await.unwrap();
        assert_eq!(store.load().await.unwrap().unwrap().bytes_committed, 50);

        // The manifest and its backup: a link there is not read as ours.
        let store = ResumeStore::for_destination(dir.join("g.bin"));
        symlink(&victim, &store.main).unwrap();
        assert!(store.load().await.is_err(), "a link at the manifest is not trusted");
        symlink(&victim, &store.backup).unwrap();
        assert!(store.load().await.is_err(), "nor one at the backup");
        symlink(&victim, &store.written).unwrap();
        // A save moves the link aside (a rename moves the name, never what a
        // link points at) and writes its own.
        store.save(&m).await.unwrap();
        untouched("links at the manifest, the backup and the journal");
        assert!(!is_link(&store.main));
        assert_eq!(store.load().await.unwrap().unwrap().bytes_committed, 50);
        // The journal's link is ignored, not followed.
        assert_eq!(store.load_with_written(Some(boot(Some(1), 1_000))).await.unwrap().unwrap().bytes_committed, 50);
        untouched("after loading");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn clear_removes_every_artifact() {
        let dir = tmpdir("clear");
        let dest = dir.join("f.bin");
        let store = ResumeStore::for_destination(&dest);
        store.save(&manifest(100, &[(0, 50)])).await.unwrap();
        store.save(&manifest(100, &[(0, 100)])).await.unwrap();
        assert!(store.main.exists() && store.backup.exists());

        store.clear().await.unwrap();
        assert!(!store.main.exists());
        assert!(!store.backup.exists());
        assert!(!store.temp.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    fn boot(id: Option<u32>, at: u64) -> BootStamp {
        BootStamp { boot_id: id, boot_unix_ms: at }
    }

    #[test]
    fn a_boot_is_the_same_only_when_both_signs_agree() {
        let a = boot(Some(7), 1_000_000);
        assert!(a.same_boot(&boot(Some(7), 1_000_000 + 5_000)));
        assert!(!a.same_boot(&boot(Some(8), 1_000_000)), "another counter is another boot");
        assert!(!a.same_boot(&boot(Some(7), 1_000_000 + 2 * 60 * 60 * 1000)), "a counter reused hours apart is not trusted");
        assert!(boot(None, 1_000_000).same_boot(&boot(Some(7), 1_000_000 + 9_000)));
        assert!(!boot(None, 1_000_000).same_boot(&boot(None, 1_000_000 + 11_000)), "without a counter, ten seconds");
        // Linux' boot id is a UUID, folded to the counter's size
        assert_eq!(boot_id_of("00000001-0002-0003-0004-000000000005
"), Some(0x0000_0001 ^ 0x0002_0003 ^ 0x0004_0000 ^ 0x0000_0005));
        assert_ne!(boot_id_of("6a1c2f0e-58a1-4f0b-9c55-0d6a3f1b7c21"), boot_id_of("6a1c2f0e-58a1-4f0b-9c55-0d6a3f1b7c22"));
        assert_eq!(boot_id_of("not a uuid"), None);
        assert_eq!(boot_id_of(""), None);
    }

    #[test]
    fn this_boot_can_be_told_on_windows() {
        let now = BootStamp::current();
        if cfg!(any(windows, target_os = "linux", target_os = "android")) {
            let now = now.expect("a boot stamp on Windows and on Linux");
            assert!(now.same_boot(&BootStamp::current().unwrap()));
            assert!(now.boot_id.is_some(), "the system's own id of this boot");
        }
    }

    #[tokio::test]
    async fn the_written_journal_adds_progress_only_within_the_same_boot_and_download() {
        let dir = tmpdir("journal");
        let store = ResumeStore::for_destination(dir.join("f.bin"));
        let m = manifest(10_000, &[(0, 1000)]);
        store.save(&m).await.unwrap();
        let here = boot(Some(3), 5_000_000);
        let written = RangeSet::from_unsorted(vec![ByteRange::new(0, 4000), ByteRange::new(6000, 7000)]);
        store.save_written(&m, &written, here).await.unwrap();

        let same = store.load_with_written(Some(boot(Some(3), 5_000_400))).await.unwrap().unwrap();
        assert_eq!(same.committed.as_slice(), written.as_slice());
        assert_eq!(same.bytes_committed, 5000);

        let restarted = store.load_with_written(Some(boot(Some(4), 5_090_000))).await.unwrap().unwrap();
        assert_eq!(restarted.bytes_committed, 1000, "after a restart only the fsynced ranges count");
        let unknown = store.load_with_written(None).await.unwrap().unwrap();
        assert_eq!(unknown.bytes_committed, 1000);

        // Another download at the same destination.
        let other = ResumeManifest { download_id: "dl-2".into(), ..m.clone() };
        store.save(&other).await.unwrap();
        assert_eq!(store.load_with_written(Some(here)).await.unwrap().unwrap().bytes_committed, 1000);

        // A torn or tampered journal is ignored.
        store.save(&m).await.unwrap();
        std::fs::write(&store.written, b"{ torn").unwrap();
        assert_eq!(store.load_with_written(Some(here)).await.unwrap().unwrap().bytes_committed, 1000);
        let past_end = RangeSet::from_unsorted(vec![ByteRange::new(0, 20_000)]);
        store.save_written(&m, &past_end, here).await.unwrap();
        assert_eq!(store.load_with_written(Some(here)).await.unwrap().unwrap().bytes_committed, 1000);

        // Ranges out of order, one past the end of the resource, with a total
        // that matches their face: canonicalised, then refused.
        let crafted = serde_json::json!({
            "format_version": FORMAT_VERSION, "download_id": "dl-1", "source_url": "https://example.com/f.bin",
            "boot": here, "bytes_written": 4000,
            "written": { "ranges": [ { "start": 8000, "end": 11000 }, { "start": 0, "end": 1000 } ] }
        });
        std::fs::write(&store.written, serde_json::to_vec(&crafted).unwrap()).unwrap();
        assert_eq!(store.load_with_written(Some(here)).await.unwrap().unwrap().bytes_committed, 1000);

        store.clear().await.unwrap();
        assert!(!store.written.exists() && !store.written_temp.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A journal written before the first rollback of an inconsistent source
    /// (still segmented: `single_stream` false) never brings its ranges back
    /// to the manifest after it, even when it could not be removed; one
    /// written on the manifest's own rung still applies (review of the Hybrid).
    #[tokio::test]
    async fn a_journal_from_before_a_rollback_never_applies_after_it() {
        let dir = tmpdir("journal-rung");
        let store = ResumeStore::for_destination(dir.join("f.bin"));
        let here = boot(Some(3), 5_000_000);
        let before = manifest(10_000, &[(0, 1000)]);
        store.save(&before).await.unwrap();
        let mixed = RangeSet::from_unsorted(vec![ByteRange::new(0, 6000)]);
        store.save_written(&before, &mixed, here).await.unwrap();

        // The rollback: nothing committed, first rung, segmented; the old
        // journal is still on disk.
        let rolled = ResumeManifest { inconsistent_restarts: 1, single_stream: false, ..manifest(10_000, &[]) };
        store.save(&rolled).await.unwrap();
        let after = store.load_with_written(Some(here)).await.unwrap().unwrap();
        assert_eq!(after.bytes_committed, 0, "the mixed ranges of the journal from the rung before stay away");

        let fresh = RangeSet::from_unsorted(vec![ByteRange::new(0, 2000)]);
        store.save_written(&rolled, &fresh, here).await.unwrap();
        let again = store.load_with_written(Some(here)).await.unwrap().unwrap();
        assert_eq!(again.bytes_committed, 2000, "a journal of the same rung applies");
        store.clear().await.unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn completion_needs_every_byte() {
        assert!(!manifest(1000, &[(0, 999)]).is_complete());
        assert!(manifest(1000, &[(0, 1000)]).is_complete());
        // Two ranges with a hole must not count as complete.
        assert!(!manifest(1000, &[(0, 400), (500, 1000)]).is_complete());
    }
}
