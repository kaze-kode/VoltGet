// SPDX-License-Identifier: AGPL-3.0-only
//! Which helper binary may run: approved builds only.
//!
//! A [`HelperSource`] says where a helper *might* be — a development cache
//! today; a managed per-user cache, an installer location or a bundle later.
//! [`Helpers::resolve`] then decides whether what is there may run:
//!
//! 1. an absolute path to an existing regular file (never a `PATH` lookup);
//! 2. its SHA-256 is on the approved list for that helper;
//! 3. the version it reports matches the approved build.
//!
//! A missing binary, a replaced or corrupted one, and a different version are
//! all refused, each with its own error, before the media engine runs it.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::process::{self, RunOptions};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HelperKind {
    Ffmpeg,
    Ffprobe,
    YtDlp,
    /// QuickJS-NG: the JavaScript runtime yt-dlp uses for some sites' players.
    QuickJs,
    /// Deno: the alternative JavaScript runtime for yt-dlp.
    Deno,
}

impl HelperKind {
    pub fn display_name(self) -> &'static str {
        match self {
            HelperKind::Ffmpeg => "FFmpeg",
            HelperKind::Ffprobe => "ffprobe",
            HelperKind::YtDlp => "yt-dlp",
            HelperKind::QuickJs => "QuickJS",
            HelperKind::Deno => "Deno",
        }
    }

    fn version_args(self) -> &'static [&'static str] {
        match self {
            HelperKind::Ffmpeg | HelperKind::Ffprobe => &["-hide_banner", "-version"],
            HelperKind::YtDlp => &["--ignore-config", "--version"],
            HelperKind::QuickJs | HelperKind::Deno => &["--version"],
        }
    }

    /// The tool's folder (in `media/` and in the development cache) and the
    /// executable's file name, on the system this build runs on.
    pub fn file(self) -> (&'static str, &'static str) {
        self.file_for(HelperTarget::CURRENT)
    }

    /// [`HelperKind::file`] for `target`: the folders are the same on every
    /// system, the file names are each publisher's own (`yt-dlp_linux` is
    /// what yt-dlp calls its Linux build; QuickJS-NG's `qjs-linux-x86_64`
    /// is kept as `qjs`, as `qjs.exe` is on Windows).
    pub fn file_for(self, target: HelperTarget) -> (&'static str, &'static str) {
        match (target, self) {
            (HelperTarget::Windows, HelperKind::YtDlp) => ("yt-dlp", "yt-dlp.exe"),
            (HelperTarget::Windows, HelperKind::Ffmpeg) => ("ffmpeg", "ffmpeg.exe"),
            (HelperTarget::Windows, HelperKind::Ffprobe) => ("ffmpeg", "ffprobe.exe"),
            (HelperTarget::Windows, HelperKind::QuickJs) => ("quickjs", "qjs.exe"),
            (HelperTarget::Windows, HelperKind::Deno) => ("deno", "deno.exe"),
            (HelperTarget::Linux, HelperKind::YtDlp) => ("yt-dlp", "yt-dlp_linux"),
            (HelperTarget::Linux, HelperKind::Ffmpeg) => ("ffmpeg", "ffmpeg"),
            (HelperTarget::Linux, HelperKind::Ffprobe) => ("ffmpeg", "ffprobe"),
            (HelperTarget::Linux, HelperKind::QuickJs) => ("quickjs", "qjs"),
            // No Linux build of Deno is approved: never found, so `Missing`.
            (HelperTarget::Linux, HelperKind::Deno) => ("deno", "deno"),
        }
    }
}

/// The system a set of helper builds is for. The layout is the same on
/// both; the file names and the approved builds are not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HelperTarget {
    Windows,
    Linux,
}

impl HelperTarget {
    /// The system this build of VoltGet runs on: Windows, else Linux (the
    /// only other system VoltGet is built for).
    pub const CURRENT: HelperTarget = if cfg!(windows) { HelperTarget::Windows } else { HelperTarget::Linux };

    /// The builds approved for this system (see `docs/MEDIA-HELPERS.md`).
    pub const fn approved(self) -> &'static [ApprovedBuild] {
        match self {
            HelperTarget::Windows => WINDOWS_APPROVED,
            HelperTarget::Linux => LINUX_APPROVED,
        }
    }
}

/// A file an approved build loads from its own folder (an FFmpeg DLL),
/// pinned like the executable itself. `name` is its path from that folder,
/// with `/` between folders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Companion {
    pub name: &'static str,
    pub sha256: &'static str,
}

/// One approved build of a helper.
#[derive(Debug, Clone, Copy)]
pub struct ApprovedBuild {
    pub kind: HelperKind,
    /// Exactly as the binary reports it (first line for FFmpeg's
    /// `ffmpeg version <this> …`; the whole output for yt-dlp).
    pub version: &'static str,
    pub sha256: &'static str,
    pub source: &'static str,
    /// Its folder in the development cache: `<tool>/<dev_folder>/<exe>`.
    pub dev_folder: &'static str,
    /// Files beside the executable that it loads (a shared FFmpeg build's
    /// DLLs): every one must be present with exactly this content, and all
    /// are held unchangeable while the helper runs.
    pub companions: &'static [Companion],
}

const BTBN_90: &[Companion] = &[
    Companion { name: "avcodec-63.dll", sha256: "1f337099b43add3f0056cae2307798ddc973ed47b6c2bf9614ca9487b2113e8a" },
    Companion { name: "avdevice-63.dll", sha256: "91f265ed87c5307ad62f894f7f8ad0270f7d169583ca198758dc4c1491982e10" },
    Companion { name: "avfilter-12.dll", sha256: "93970e3cef39957d8d793d1fae3d3383e368b7293165405eea74f84eba8fa5fa" },
    Companion { name: "avformat-63.dll", sha256: "db91f482e63d872e1a2f8012b29cb38377d4e93e62f27e9a755139441e44bf19" },
    Companion { name: "avutil-61.dll", sha256: "f18c12fee762456739e897e486bcfd80685e56e016f31147b1bf39eb79b93998" },
    Companion { name: "swresample-7.dll", sha256: "31f41426514189dba940d964e6c85c6dd164bc625c046426436046f8ff367b19" },
    Companion { name: "swscale-10.dll", sha256: "20926fc8116561c534911bdbc1b00a61adc75d45392888a1189d214192e460d9" },
];

const BTBN_81: &[Companion] = &[
    Companion { name: "avcodec-62.dll", sha256: "b4913b0f6841a49f7b825bcf3d4f3e67b61ce3af172fb5255dab92327b790f17" },
    Companion { name: "avdevice-62.dll", sha256: "9a28a7689776795946239a44632afe3a89746ca6b16a47df689ae7d617cfd44b" },
    Companion { name: "avfilter-11.dll", sha256: "3adab079064b6346621f61b22523e5ed039ffa6a4b3033a7e4b2c3acffa8f1d2" },
    Companion { name: "avformat-62.dll", sha256: "915b86709e4f9970bde483d1505365e1c227d12b484e6a52b50dc3a511ff88fb" },
    Companion { name: "avutil-60.dll", sha256: "4f03d53ccd217d29c057f9a4dc77ac2b8f9f355990a8b593ab91b409449e23d3" },
    Companion { name: "swresample-6.dll", sha256: "0937e1a1c4ad4a3d47f8244ab4ab404884091a0bff288aa46a284a175e1d473c" },
    Companion { name: "swscale-9.dll", sha256: "349d5bb6fd8a56cbf352de5843b2079b41ef050bf0b8af20725e1d933d9a2caf" },
];

/// The builds approved on the system this build runs on: [`WINDOWS_APPROVED`]
/// or [`LINUX_APPROVED`]. Every check of a helper uses this list.
pub const APPROVED: &[ApprovedBuild] = HelperTarget::CURRENT.approved();

/// Approved Windows builds (see `docs/MEDIA-HELPERS.md`). The gyan.dev FFmpeg is the
/// GPL build validated in Phase C (development and benchmark baseline only;
/// never shipped). The BtbN builds are LGPL (`--enable-version3`, no GPL
/// parts), shared: every DLL is a pinned companion. QuickJS-NG and Deno are
/// the JavaScript runtimes yt-dlp can use.
pub const WINDOWS_APPROVED: &[ApprovedBuild] = &[
    // The unpacked build VoltGet installs: it starts without unpacking itself first.
    ApprovedBuild {
        kind: HelperKind::YtDlp,
        version: "2026.08.19",
        sha256: "25a7fd29381d2487ea8380b9fe1cff34ae5bb264bc733cfd430595bae52aa309",
        source: "https://github.com/yt-dlp/yt-dlp/releases/download/2026.08.19/yt-dlp_win.zip",
        dev_folder: "2026.08.19-win",
        companions: crate::ytdlp_files::YTDLP_2026_08_19,
    },
    // The same release as one file: what a user may have in their own folder.
    ApprovedBuild {
        kind: HelperKind::YtDlp,
        version: "2026.08.19",
        sha256: "66674953fe251b89f4d08c5f0e35e0728679bd67ab3d7d05c0562af101dd3e7a",
        source: "https://github.com/yt-dlp/yt-dlp/releases/download/2026.08.19/yt-dlp.exe",
        dev_folder: "2026.08.19",
        companions: &[],
    },
    ApprovedBuild {
        kind: HelperKind::Ffmpeg,
        version: "9.0.1-essentials_build-www.gyan.dev",
        sha256: "72a489eccd008c2ec2c0a5856c5c75bc3d8bbfa90166c4566865c246445e6aa3",
        source: "https://www.gyan.dev/ffmpeg/builds/packages/ffmpeg-9.0.1-essentials_build.7z",
        dev_folder: "9.0.1-essentials-gyan",
        companions: &[],
    },
    ApprovedBuild {
        kind: HelperKind::Ffprobe,
        version: "9.0.1-essentials_build-www.gyan.dev",
        sha256: "19202b23c0043f15ad1b7bce2344f406fd52bd6efd8f995ce02e7392a1cec52f",
        source: "https://www.gyan.dev/ffmpeg/builds/packages/ffmpeg-9.0.1-essentials_build.7z",
        dev_folder: "9.0.1-essentials-gyan",
        companions: &[],
    },
    ApprovedBuild {
        kind: HelperKind::Ffmpeg,
        version: "n9.0.2-25-g67b60c310b-20261010",
        sha256: "28d11b5e0ca5a6a5784d3b5adf0f9c871278934207814ae8fffc1b83821ed7a7",
        source: "https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-10-10-13-04/ffmpeg-n9.0.2-25-g67b60c310b-win64-lgpl-shared-9.0.zip",
        dev_folder: "n9.0.2-lgpl-btbn",
        companions: BTBN_90,
    },
    ApprovedBuild {
        kind: HelperKind::Ffprobe,
        version: "n9.0.2-25-g67b60c310b-20261010",
        sha256: "46c581840fc164d21bf586420b9b1aff8c60a4e1bb0c1ed39bbf95ebe49f78bc",
        source: "https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-10-10-13-04/ffmpeg-n9.0.2-25-g67b60c310b-win64-lgpl-shared-9.0.zip",
        dev_folder: "n9.0.2-lgpl-btbn",
        companions: BTBN_90,
    },
    ApprovedBuild {
        kind: HelperKind::Ffmpeg,
        version: "n8.1.3-17-gc389840894-20261010",
        sha256: "6ba163ef8975f92e8506096dd34b42e07f05f05005933562bd9c07ae392cefbb",
        source: "https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-10-10-13-04/ffmpeg-n8.1.3-17-gc389840894-win64-lgpl-shared-8.1.zip",
        dev_folder: "n8.1.3-lgpl-btbn",
        companions: BTBN_81,
    },
    ApprovedBuild {
        kind: HelperKind::Ffprobe,
        version: "n8.1.3-17-gc389840894-20261010",
        sha256: "85a01dd879715ed49e55f004417cc18644aae03c84c4a6306e5769a5b0105d07",
        source: "https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-10-10-13-04/ffmpeg-n8.1.3-17-gc389840894-win64-lgpl-shared-8.1.zip",
        dev_folder: "n8.1.3-lgpl-btbn",
        companions: BTBN_81,
    },
    ApprovedBuild {
        kind: HelperKind::QuickJs,
        version: "0.17.0",
        sha256: "2aeabf0092c3262d6b2609824418f7dd7ed1f1df939f73b2b15645230cac0d77",
        source: "https://github.com/quickjs-ng/quickjs/releases/download/v0.17.0/qjs-windows-x86_64.exe",
        dev_folder: "0.17.0",
        companions: &[],
    },
    ApprovedBuild {
        kind: HelperKind::Deno,
        version: "2.9.7",
        sha256: "e020f3e232bd16e33768dee528e5983349c962952051ced0a5d58ad42f5d9b33",
        source: "https://github.com/denoland/deno/releases/download/v2.9.7/deno-x86_64-pc-windows-msvc.zip",
        dev_folder: "2.9.7",
        companions: &[],
    },
];

/// Approved Linux (x86-64) builds, exactly what `scripts/media-bundle.linux.json`
/// ships (`tests/bundle_manifest.rs`; `docs/MEDIA-HELPERS.md`, Linux). FFmpeg
/// is BtbN's LGPL build of the same 9.0 branch as the Windows pin, every
/// library linked in (only the C library and `libgcc_s` come from the
/// system), so it has no companions. No Deno build is approved on Linux.
pub const LINUX_APPROVED: &[ApprovedBuild] = &[
    ApprovedBuild {
        kind: HelperKind::YtDlp,
        version: "2026.08.19",
        sha256: "58162f9bfdc27458ea47bfcb311cf47028f17d8154a8bf7d689861d46399230a",
        source: "https://github.com/yt-dlp/yt-dlp/releases/download/2026.08.19/yt-dlp_linux",
        dev_folder: "2026.08.19-linux",
        companions: &[],
    },
    ApprovedBuild {
        kind: HelperKind::Ffmpeg,
        version: "n9.0.2-39-g7adfbe40dc-20261031",
        sha256: "d372f20463a8ffb9eef1675242cdbf9aae19b647503b073fc9b5b1f42b91c94a",
        source: "https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-10-31-12-59/ffmpeg-n9.0.2-39-g7adfbe40dc-linux64-lgpl-9.0.tar.xz",
        dev_folder: "n9.0.2-39-lgpl-btbn-linux64",
        companions: &[],
    },
    ApprovedBuild {
        kind: HelperKind::Ffprobe,
        version: "n9.0.2-39-g7adfbe40dc-20261031",
        sha256: "9a7f735d3df4f56dd8406cd7a03a227686bec55b1edc496c25bd8b1867e44498",
        source: "https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-10-31-12-59/ffmpeg-n9.0.2-39-g7adfbe40dc-linux64-lgpl-9.0.tar.xz",
        dev_folder: "n9.0.2-39-lgpl-btbn-linux64",
        companions: &[],
    },
    ApprovedBuild {
        kind: HelperKind::QuickJs,
        version: "0.17.0",
        sha256: "0bfc02511a9f549c28b53880d988fc7cd5d361e90c5e8afdfcd7dc6774ceace5",
        source: "https://github.com/quickjs-ng/quickjs/releases/download/v0.17.0/qjs-linux-x86_64",
        dev_folder: "0.17.0-linux-x86_64",
        companions: &[],
    },
];

/// Where a helper might be found. Only the candidates' paths come from here;
/// whether one may run is decided by [`Helpers::resolve`].
pub trait HelperSource: Send + Sync {
    fn candidate(&self, kind: HelperKind) -> Option<PathBuf>;
}

/// The development cache (`VOLTGET_DEV_HELPERS`, see `docs/MEDIA-HELPERS.md`):
/// `<tool>/<dev_folder>/<file>`, e.g. `yt-dlp/2026.08.19/yt-dlp.exe` on
/// Windows, `ffmpeg/n9.0.2-39-lgpl-btbn-linux64/ffprobe` on Linux.
pub struct DevCache {
    root: PathBuf,
}

impl DevCache {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// From `VOLTGET_DEV_HELPERS`, when set to an absolute directory.
    pub fn from_env() -> Option<Self> {
        let set = std::env::var_os("VOLTGET_DEV_HELPERS")?;
        let root = PathBuf::from(set);
        (root.is_absolute() && root.is_dir()).then(|| Self::new(root))
    }

    /// For tests that exist to prove what the real helpers do: the cache is
    /// required. Its absence fails the test with what to set, and is never a
    /// pass. (Until owner directive 07, such tests returned early and were
    /// counted as passed in every gate run without the cache.)
    pub fn required() -> Self {
        match Self::from_env() {
            Some(c) => c,
            None => panic!(
                "REQUIRED HELPER MISSING: VOLTGET_DEV_HELPERS must name the approved helper cache                  (docs/MEDIA-HELPERS.md). This test proves real FFmpeg/yt-dlp behaviour and is never skipped;                  exclude it explicitly (--skip) if you cannot run it, and report it as not run."
            ),
        }
    }
}

impl HelperSource for DevCache {
    fn candidate(&self, kind: HelperKind) -> Option<PathBuf> {
        let (dir, exe) = kind.file();
        APPROVED
            .iter()
            .filter(|b| b.kind == kind)
            .map(|b| self.root.join(dir).join(b.dev_folder).join(exe))
            .find(|p| p.is_file())
    }
}

/// The helpers installed with VoltGet: `media\` beside `VoltGet.exe`, one
/// folder per tool (`ffmpeg\` with its DLLs, `yt-dlp\`, `quickjs\`,
/// `deno\`); on Linux `media/` beside the `voltget` executable, with the
/// Linux file names ([`HelperKind::file`]). Installed is not trusted: every
/// file is still checked against the approved builds before each use,
/// exactly as any other source.
pub struct Bundled {
    root: PathBuf,
}

impl Bundled {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `media\` beside the running executable.
    pub fn beside_exe() -> Option<Self> {
        let exe = std::env::current_exe().ok()?;
        Some(Self::new(exe.parent()?.join("media")))
    }
}

impl HelperSource for Bundled {
    fn candidate(&self, kind: HelperKind) -> Option<PathBuf> {
        let (dir, exe) = kind.file();
        let p = self.root.join(dir).join(exe);
        p.is_file().then_some(p)
    }
}

/// A folder the user chose, holding the helpers they installed themselves:
/// `ffmpeg.exe`, `ffprobe.exe`, `yt-dlp.exe`, directly or in a `bin`
/// subfolder (as FFmpeg's own archives lay them out). Only where to look
/// comes from the user; what may run is still decided by the approved
/// builds, so a folder cannot make an unapproved binary run.
pub struct UserFolder {
    root: PathBuf,
}

impl UserFolder {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl HelperSource for UserFolder {
    fn candidate(&self, kind: HelperKind) -> Option<PathBuf> {
        let (_, exe) = kind.file();
        [self.root.join(exe), self.root.join("bin").join(exe)].into_iter().find(|p| p.is_file())
    }
}

/// The first source that has a candidate.
pub struct Chain(pub Vec<Box<dyn HelperSource>>);

impl HelperSource for Chain {
    fn candidate(&self, kind: HelperKind) -> Option<PathBuf> {
        self.0.iter().find_map(|s| s.candidate(kind))
    }
}

/// A fixed path per helper — for tests, and later for an installer location.
#[derive(Default)]
pub struct FixedPaths(pub HashMap<HelperKind, PathBuf>);

impl HelperSource for FixedPaths {
    fn candidate(&self, kind: HelperKind) -> Option<PathBuf> {
        self.0.get(&kind).cloned()
    }
}

/// A helper that passed every check.
#[derive(Debug, Clone)]
pub struct HelperBinary {
    pub kind: HelperKind,
    pub path: PathBuf,
    pub version: String,
    pub sha256: String,
    /// The approved build's companion files, as found beside it: path and
    /// pinned SHA-256. Each is checked again, under a lock, at every run.
    pub companions: Vec<(PathBuf, String)>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HelperError {
    #[error("{} is not installed", .0.display_name())]
    Missing(HelperKind),
    #[error("{} at the expected location is not an approved build (it may be damaged or replaced)", .0.display_name())]
    NotApproved(HelperKind),
    #[error("{} reports version {found:?}, not the approved {expected}", kind.display_name())]
    WrongVersion {
        kind: HelperKind,
        found: String,
        expected: &'static str,
    },
    #[error("{} could not be checked: {why}", kind.display_name())]
    Unusable { kind: HelperKind, why: String },
}

type Fingerprint = (PathBuf, u64, Option<SystemTime>);

/// Tests only: called between a helper's approval hash and its version
/// check, the moment a file could be swapped.
#[cfg(test)]
static BETWEEN_CHECKS: Mutex<Option<fn(&Path)>> = Mutex::new(None);

impl std::fmt::Debug for Helpers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Helpers").field("approved", &self.approved.len()).finish()
    }
}

pub struct Helpers {
    source: Box<dyn HelperSource>,
    approved: Vec<ApprovedBuild>,
    temp_dir: PathBuf,
    /// Verified binaries by path, size and modification time, so a 100 MB
    /// FFmpeg is hashed once per process rather than once per job. Any change
    /// to the file changes the key and it is verified again.
    verified: Mutex<HashMap<Fingerprint, HelperBinary>>,
}

impl Helpers {
    pub fn new(source: Box<dyn HelperSource>, temp_dir: PathBuf) -> Self {
        Self::with_approved(source, temp_dir, APPROVED.to_vec())
    }

    pub fn with_approved(source: Box<dyn HelperSource>, temp_dir: PathBuf, approved: Vec<ApprovedBuild>) -> Self {
        Self {
            source,
            approved,
            temp_dir,
            verified: Mutex::new(HashMap::new()),
        }
    }

    /// Where this would look for `kind`, without checking it.
    pub fn candidate(&self, kind: HelperKind) -> Option<PathBuf> {
        self.source.candidate(kind)
    }

    pub async fn resolve(&self, kind: HelperKind) -> Result<HelperBinary, HelperError> {
        let path = self.source.candidate(kind).ok_or(HelperError::Missing(kind))?;
        if !path.is_absolute() {
            return Err(HelperError::NotApproved(kind));
        }
        let meta = std::fs::symlink_metadata(&path).map_err(|_| HelperError::Missing(kind))?;
        if !meta.file_type().is_file() {
            return Err(HelperError::NotApproved(kind));
        }
        let key = (path.clone(), meta.len(), meta.modified().ok());
        if let Some(b) = self.verified.lock().unwrap().get(&key) {
            return Ok(b.clone());
        }

        let hash_path = path.clone();
        let sha256 = tokio::task::spawn_blocking(move || sha256_file(&hash_path))
            .await
            .map_err(|e| HelperError::Unusable { kind, why: e.to_string() })?
            .map_err(|e| HelperError::Unusable { kind, why: e.to_string() })?;
        let build = self
            .approved
            .iter()
            .find(|b| b.kind == kind && b.sha256.eq_ignore_ascii_case(&sha256))
            .copied()
            .ok_or(HelperError::NotApproved(kind))?;

        // Every companion file must be there, with exactly the approved content.
        let folder = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut companions = Vec::new();
        for c in build.companions {
            let p = c.name.split('/').fold(folder.clone(), |p, part| p.join(part));
            let meta = std::fs::symlink_metadata(&p).map_err(|_| HelperError::NotApproved(kind))?;
            if !meta.file_type().is_file() {
                return Err(HelperError::NotApproved(kind));
            }
            let hp = p.clone();
            let got = tokio::task::spawn_blocking(move || sha256_file(&hp))
                .await
                .map_err(|e| HelperError::Unusable { kind, why: e.to_string() })?
                .map_err(|e| HelperError::Unusable { kind, why: e.to_string() })?;
            if !got.eq_ignore_ascii_case(c.sha256) {
                return Err(HelperError::NotApproved(kind));
            }
            companions.push((p, c.sha256.to_string()));
        }
        if !nothing_unexpected(&path, &companions).map_err(|e| HelperError::Unusable { kind, why: e.to_string() })? {
            return Err(HelperError::NotApproved(kind));
        }
        let candidate = HelperBinary {
            kind,
            path: path.clone(),
            version: String::new(),
            sha256: sha256.clone(),
            companions,
        };
        #[cfg(test)]
        if let Some(swap) = *BETWEEN_CHECKS.lock().unwrap() {
            swap(&candidate.path);
        }
        let args: Vec<OsString> = kind.version_args().iter().map(OsString::from).collect();
        let opts = RunOptions {
            max_stdout: 64 * 1024,
            ..RunOptions::new(self.temp_dir.join("version-check"), Duration::from_secs(60), Arc::new(AtomicBool::new(false)))
        };
        // Through the lock real runs take (MED-D6): the file and its
        // companions cannot change while the version check runs, and are
        // hashed again through it, so what answers is the approved build.
        let out = process::run_binary(&candidate, &args, &opts)
            .await
            .map_err(|e| HelperError::Unusable { kind, why: e.to_string() })?;
        let text = String::from_utf8_lossy(&out.stdout);
        let found = reported_version(kind, &text);
        if !out.success() || found != build.version {
            return Err(HelperError::WrongVersion {
                kind,
                found,
                expected: build.version,
            });
        }
        let binary = HelperBinary {
            version: found,
            ..candidate
        };
        // A gate run names the exact build behind its results.
        let configuration = text.lines().find_map(|l| l.trim().strip_prefix("configuration:")).map(str::trim);
        crate::evidence::record(&binary, configuration);
        self.verified.lock().unwrap().insert(key, binary.clone());
        Ok(binary)
    }
}

/// Whether the folder of an unpacked build (one with companions in folders of
/// its own, such as yt-dlp's `_internal`) holds its approved files and nothing
/// else. Python takes modules from there by name, so a file nobody approved
/// could be loaded without any approved file having changed. A link or
/// junction in it is refused, not followed. Any other build shares its folder
/// with whatever else is there: always true.
pub(crate) fn nothing_unexpected(exe: &Path, companions: &[(PathBuf, String)]) -> std::io::Result<bool> {
    let Some(folder) = exe.parent() else { return Ok(false) };
    if companions.iter().all(|(p, _)| p.parent() == Some(folder)) {
        return Ok(true);
    }
    let expected: std::collections::HashSet<&Path> = companions.iter().map(|(p, _)| p.as_path()).chain([exe]).collect();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(d) = folders.pop() {
        for e in std::fs::read_dir(&d)? {
            let e = e?;
            // Of the entry itself, never of what a link points at; a junction is neither file nor folder here.
            let t = e.file_type()?;
            let p = e.path();
            if t.is_dir() && expected.iter().any(|x| x.starts_with(&p)) {
                folders.push(p);
            } else if !t.is_file() || !expected.contains(p.as_path()) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn reported_version(kind: HelperKind, output: &str) -> String {
    let first = output.lines().next().unwrap_or("").trim();
    match kind {
        HelperKind::YtDlp | HelperKind::QuickJs => first.to_string(),
        HelperKind::Deno => first.strip_prefix("deno ").unwrap_or(first).split(' ').next().unwrap_or("").to_string(),
        HelperKind::Ffmpeg => first.strip_prefix("ffmpeg version ").unwrap_or(first).split(' ').next().unwrap_or("").to_string(),
        HelperKind::Ffprobe => first.strip_prefix("ffprobe version ").unwrap_or(first).split(' ').next().unwrap_or("").to_string(),
    }
}

pub(crate) fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_read_from_the_first_line_only() {
        assert_eq!(
            reported_version(HelperKind::Ffmpeg, "ffmpeg version 9.0.1-essentials_build-www.gyan.dev Copyright (c) 2000-2026\nbuilt with gcc"),
            "9.0.1-essentials_build-www.gyan.dev"
        );
        assert_eq!(reported_version(HelperKind::YtDlp, "2026.08.19\n"), "2026.08.19");
        assert_eq!(reported_version(HelperKind::Ffprobe, "something else"), "something");
    }

    /// O2: beside an unpacked build's approved files nothing else may be, in any folder of it, and a
    /// link or junction is refused rather than followed. A build that is only files beside each other
    /// (FFmpeg and its DLLs) may share its folder, as before.
    #[test]
    fn an_unpacked_build_with_a_file_nobody_approved_is_refused() {
        let dir = std::env::temp_dir().join(format!("voltget-o2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let inner = dir.join("_internal").join("pkg");
        std::fs::create_dir_all(&inner).unwrap();
        let (exe, dll, module) = (dir.join("yt-dlp.exe"), dir.join("_internal").join("python310.dll"), inner.join("a.pyd"));
        for f in [&exe, &dll, &module] {
            std::fs::write(f, b"x").unwrap();
        }
        let pinned = vec![(dll.clone(), String::new()), (module.clone(), String::new())];
        assert!(nothing_unexpected(&exe, &pinned).unwrap());
        for extra in [dir.join("version.dll"), dir.join("_internal").join("hook.py"), inner.join("b.pyd")] {
            std::fs::write(&extra, b"x").unwrap();
            assert!(!nothing_unexpected(&exe, &pinned).unwrap(), "{}", extra.display());
            std::fs::remove_file(&extra).unwrap();
        }
        std::fs::create_dir(dir.join("_internal").join("more")).unwrap();
        assert!(!nothing_unexpected(&exe, &pinned).unwrap(), "a folder nobody approved");
        std::fs::remove_dir(dir.join("_internal").join("more")).unwrap();
        #[cfg(windows)]
        {
            let elsewhere = dir.with_extension("elsewhere");
            let _ = std::fs::remove_dir_all(&elsewhere);
            std::fs::rename(&inner, &elsewhere).unwrap();
            let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&inner).arg(&elsewhere).output().unwrap();
            assert!(made.status.success(), "{made:?}");
            assert!(!nothing_unexpected(&exe, &pinned).unwrap(), "a junction in the place of an approved folder");
            std::fs::remove_dir(&inner).unwrap();
            std::fs::rename(&elsewhere, &inner).unwrap();
        }
        assert!(nothing_unexpected(&exe, &pinned).unwrap());
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        assert!(nothing_unexpected(&exe, &[(dir.join("avutil.dll"), String::new())]).unwrap(), "FFmpeg may share its folder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct At(PathBuf);
    impl HelperSource for At {
        fn candidate(&self, _: HelperKind) -> Option<PathBuf> {
            Some(self.0.clone())
        }
    }

    /// MED-D6: a helper approved by its hash and then replaced before its
    /// version check is not run. Before, the version check started whatever
    /// was at the path by then, unlocked: once, as VoltGet, code nobody
    /// approved. (Each real run was already locked and hashed again.)
    #[cfg(windows)]
    #[tokio::test]
    async fn a_helper_replaced_after_its_hash_is_not_run_to_ask_its_version() {
        let system = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join("System32");
        let dir = std::env::temp_dir().join(format!("voltget-med-d6-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("yt-dlp.exe");
        std::fs::copy(system.join("where.exe"), &exe).unwrap();
        let approved = ApprovedBuild {
            kind: HelperKind::YtDlp,
            version: "the approved build",
            sha256: Box::leak(sha256_file(&exe).unwrap().into_boxed_str()),
            source: "test",
            dev_folder: "test",
            companions: &[],
        };
        fn swap(path: &Path) {
            if path.to_string_lossy().contains("voltget-med-d6-") {
                let system = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join("System32");
                std::fs::copy(system.join("whoami.exe"), path).unwrap();
            }
        }
        *BETWEEN_CHECKS.lock().unwrap() = Some(swap);
        let helpers = Helpers::with_approved(Box::new(At(exe.clone())), dir.join("tmp"), vec![approved]);
        let got = helpers.resolve(HelperKind::YtDlp).await;
        *BETWEEN_CHECKS.lock().unwrap() = None;
        match got {
            Err(HelperError::Unusable { why, .. }) => assert!(why.contains("changed after it was checked"), "{why}"),
            // The swapped program ran and answered for itself.
            other => panic!("the replaced file was run to ask its version: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// MED-D6 on Linux: the file is hashed again through the descriptor that
    /// is then run, so a change after the approval hash is refused.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_helper_replaced_after_its_hash_is_not_run_to_ask_its_version() {
        let dir = std::env::temp_dir().join(format!("voltget-med-d6-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join(HelperKind::YtDlp.file().1);
        std::fs::copy(std::fs::canonicalize("/bin/true").unwrap(), &exe).unwrap();
        let approved = ApprovedBuild {
            kind: HelperKind::YtDlp,
            version: "the approved build",
            sha256: Box::leak(sha256_file(&exe).unwrap().into_boxed_str()),
            source: "test",
            dev_folder: "test",
            companions: &[],
        };
        fn swap(path: &Path) {
            if path.to_string_lossy().contains("voltget-med-d6-") {
                use std::io::Write;
                std::fs::OpenOptions::new().append(true).open(path).unwrap().write_all(b"tampered").unwrap();
            }
        }
        *BETWEEN_CHECKS.lock().unwrap() = Some(swap);
        let helpers = Helpers::with_approved(Box::new(At(exe.clone())), dir.join("tmp"), vec![approved]);
        let got = helpers.resolve(HelperKind::YtDlp).await;
        *BETWEEN_CHECKS.lock().unwrap() = None;
        match got {
            Err(HelperError::Unusable { why, .. }) => assert!(why.contains("changed after it was checked"), "{why}"),
            other => panic!("the changed file was run to ask its version: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each system finds its own publishers' file names, in the same folders.
    #[test]
    fn file_names_are_each_systems_own_in_the_same_folders() {
        assert_eq!(HelperKind::YtDlp.file_for(HelperTarget::Windows), ("yt-dlp", "yt-dlp.exe"));
        assert_eq!(HelperKind::Ffprobe.file_for(HelperTarget::Windows), ("ffmpeg", "ffprobe.exe"));
        assert_eq!(HelperKind::YtDlp.file_for(HelperTarget::Linux), ("yt-dlp", "yt-dlp_linux"));
        assert_eq!(HelperKind::Ffmpeg.file_for(HelperTarget::Linux), ("ffmpeg", "ffmpeg"));
        assert_eq!(HelperKind::QuickJs.file_for(HelperTarget::Linux), ("quickjs", "qjs"));
        assert_eq!(HelperKind::Ffmpeg.file(), HelperKind::Ffmpeg.file_for(HelperTarget::CURRENT));
        let pins = |list: &[ApprovedBuild]| list.iter().map(|b| b.sha256).collect::<Vec<_>>();
        assert_eq!(pins(APPROVED), pins(HelperTarget::CURRENT.approved()));
        assert!(LINUX_APPROVED.iter().all(|b| b.kind != HelperKind::Deno), "no Deno build is approved on Linux");
        assert_eq!(HelperTarget::CURRENT == HelperTarget::Windows, cfg!(windows));
    }
}
