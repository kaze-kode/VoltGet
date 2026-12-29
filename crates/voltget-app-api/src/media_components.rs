// SPDX-License-Identifier: AGPL-3.0-only
//! Site reader updates (Video Intelligence F17).
//!
//! Video sites change their players often, and yt-dlp follows them with new
//! releases. VoltGet ships one yt-dlp build; a newer one reaches users only
//! this way:
//!
//! 1. VoltGet's release channel publishes a *component manifest*
//!    (`yt-dlp-windows-x86_64.json`, in the same signed envelope as the app's
//!    own): version, minimum VoltGet version, one archive with its two
//!    addresses, size and SHA-256, and every file in it with its own. The
//!    signed comment names the component, platform and version. The archive is
//!    yt-dlp's official build for the platform, as its authors publish it.
//! 2. VoltGet verifies the signature and that binding, refuses a manifest for
//!    another platform or a newer VoltGet, downloads the archive (from the
//!    fallback only if the source is unavailable), checks it, and unpacks it
//!    beside the installed one: `components\yt-dlp\<version>\`. A file the
//!    manifest does not list, or lists otherwise, ends it.
//! 3. A self-test runs the staged build (its version, and an extraction of a
//!    local test page) before it is switched on. A failed self-test leaves the
//!    current build in use.
//! 4. `active.json` switches to it in one rename; the previous build stays for
//!    rollback.
//!
//! What may run is still decided by approved builds: the SHA-256 in a
//! manifest whose signature verifies (checked again at every start) is the
//! only thing that adds one. No code downloaded any other way is run, and
//! yt-dlp's own updater (`-U`) never is.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use voltget_helpers::resolve::{ApprovedBuild, Companion, HelperSource};
use voltget_helpers::HelperKind;
use voltget_update::{AssetPolicy, NetFault, TrustedKey};

/// The components this mechanism may update.
pub const UPDATABLE: &[&str] = &["yt-dlp"];
const MAX_FILE_BYTES: u64 = 200 * 1024 * 1024;
/// All files of a build together.
const MAX_BUILD_BYTES: u64 = 400 * 1024 * 1024;
const MAX_FILES: usize = 1000;
const SCHEMA: u32 = 1;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ComponentError {
    #[error("the update description is not valid: {0}")]
    Invalid(String),
    #[error("the update is not signed by VoltGet: {0}")]
    Signature(String),
    #[error("this update needs VoltGet {0} or later")]
    NeedsNewerApp(String),
    #[error("a downloaded file is not the one described: {0}")]
    Mismatch(String),
    #[error("the new site reader failed its check: {0}")]
    SelfTest(String),
    #[error("could not save the update: {0}")]
    Storage(String),
    #[error("could not download the update: {0}")]
    Fetch(String),
    #[error("no earlier site reader to go back to")]
    NothingToRollBack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentFile {
    /// Its path in the archive and in the build's folder, with `/`.
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

/// The zip the files come in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentArchive {
    pub url: String,
    #[serde(default)]
    pub mirror_url: Option<String>,
    pub size: u64,
    pub sha256: String,
    /// Where its authors publish it.
    pub upstream: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentManifest {
    pub schema: u32,
    pub component: String,
    pub platform: String,
    pub arch: String,
    pub version: String,
    /// The oldest VoltGet that may use it (`1.0.0`).
    pub min_app: String,
    pub archive: ComponentArchive,
    pub files: Vec<ComponentFile>,
}

impl ComponentManifest {
    /// `yt-dlp-windows-x86_64`: what its signature must name.
    fn signed_as(&self) -> String {
        format!("{}-{}-{}", self.component, self.platform, self.arch)
    }
}

/// The manifest's file name for this system.
fn manifest_file(component: &str) -> String {
    format!("{component}-{}-{}.json", std::env::consts::OS, std::env::consts::ARCH)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Active {
    pub version: Option<String>,
    pub previous: Option<String>,
}

/// A version also names a folder: never a path step (`.`, `..`) and never a
/// name Windows would trim (a trailing dot).
fn version_ok(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 40
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && v.bytes().any(|b| b.is_ascii_digit())
        && !v.ends_with('.')
}

/// A relative path of plain names: no step up, no drive, no stream, nothing
/// Windows would trim or read as a device's folder.
fn name_ok(n: &str) -> bool {
    n.len() <= 200
        && n.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
        })
}

fn sha_ok(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn https_ok(s: &str) -> bool {
    url::Url::parse(s).is_ok_and(|u| u.scheme() == "https" && u.username().is_empty() && u.password().is_none())
}

fn semverish(v: &str) -> Vec<u64> {
    v.split(['.', '-']).map(|p| p.parse::<u64>().unwrap_or(0)).collect()
}

/// Parse and check a manifest's shape (before or after its signature).
pub fn parse(bytes: &[u8]) -> Result<ComponentManifest, ComponentError> {
    let m: ComponentManifest = serde_json::from_slice(bytes).map_err(|e| ComponentError::Invalid(e.to_string()))?;
    if !UPDATABLE.contains(&m.component.as_str()) {
        return Err(ComponentError::Invalid(format!("unknown component {}", m.component)));
    }
    if m.schema != SCHEMA {
        return Err(ComponentError::Invalid("a format this version does not read".into()));
    }
    if m.platform != std::env::consts::OS || m.arch != std::env::consts::ARCH {
        return Err(ComponentError::Invalid(format!("it is for {} {}", m.platform, m.arch)));
    }
    if !version_ok(&m.version) || !version_ok(&m.min_app) {
        return Err(ComponentError::Invalid("version".into()));
    }
    let a = &m.archive;
    if !https_ok(&a.url) || !https_ok(&a.upstream) || !a.mirror_url.as_deref().is_none_or(https_ok) || !sha_ok(&a.sha256) || a.size == 0 || a.size > MAX_FILE_BYTES {
        return Err(ComponentError::Invalid("archive".into()));
    }
    if m.files.is_empty() || m.files.len() > MAX_FILES || m.files.iter().map(|f| f.size.min(MAX_BUILD_BYTES)).sum::<u64>() > MAX_BUILD_BYTES {
        return Err(ComponentError::Invalid("files".into()));
    }
    let (_, exe) = HelperKind::YtDlp.file();
    if !m.files.iter().any(|f| f.name == exe) {
        return Err(ComponentError::Invalid(format!("no {exe}")));
    }
    let mut names = std::collections::HashSet::new();
    for f in &m.files {
        if !name_ok(&f.name) || !sha_ok(&f.sha256) || !names.insert(f.name.to_ascii_lowercase()) {
            return Err(ComponentError::Invalid(format!("file {}", f.name)));
        }
    }
    Ok(m)
}

/// Open a published manifest and verify its signature and binding; the
/// manifest if it holds.
pub fn verify(envelope: &[u8], key: &TrustedKey) -> Result<ComponentManifest, ComponentError> {
    let (payload, sig) = voltget_update::manifest::open(envelope).map_err(|e| ComponentError::Signature(e.to_string()))?;
    let m = parse(payload.as_bytes())?;
    voltget_update::verify::verify_component(payload.as_bytes(), &sig, key, &m.signed_as(), &m.version).map_err(|e| ComponentError::Signature(e.to_string()))?;
    Ok(m)
}

/// The files of a zip whose bytes are already known to be the ones signed
/// for: stored or deflated, nothing else. Each is held to its listed size
/// and SHA-256, and the archive to the list.
fn unpack(zip: &[u8], files: &[ComponentFile], to: &Path) -> Result<(), ComponentError> {
    use std::io::Read;
    let bad = |why: &str| ComponentError::Mismatch(format!("the archive {why}"));
    let u16_at = |at: usize| zip.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize);
    let u32_at = |at: usize| zip.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let end = (0..=zip.len().saturating_sub(22)).rev().take(70_000).find(|&i| zip[i..].starts_with(b"PK\x05\x06")).ok_or_else(|| bad("has no directory"))?;
    let (count, mut at) = (u16_at(end + 10).unwrap_or(0), u32_at(end + 16).unwrap_or(usize::MAX));
    let mut left: std::collections::HashMap<&str, &ComponentFile> = files.iter().map(|f| (f.name.as_str(), f)).collect();
    for _ in 0..count {
        let cut = || bad("is cut short");
        if !zip.get(at..).is_some_and(|z| z.starts_with(b"PK\x01\x02")) {
            return Err(cut());
        }
        let (method, packed, local) = (u16_at(at + 10).ok_or_else(cut)?, u32_at(at + 20).ok_or_else(cut)?, u32_at(at + 42).ok_or_else(cut)?);
        let (n, x, c) = (u16_at(at + 28).ok_or_else(cut)?, u16_at(at + 30).ok_or_else(cut)?, u16_at(at + 32).ok_or_else(cut)?);
        let name = zip.get(at + 46..at + 46 + n).and_then(|b| std::str::from_utf8(b).ok()).ok_or_else(cut)?;
        at += 46 + n + x + c;
        if name.ends_with('/') {
            continue;
        }
        let f = left.remove(name).ok_or_else(|| bad(&format!("holds {name}, which is not in the list")))?;
        let start = local + 30 + u16_at(local.saturating_add(26)).ok_or_else(cut)? + u16_at(local + 28).ok_or_else(cut)?;
        let data = start.checked_add(packed).and_then(|e| zip.get(start..e)).ok_or_else(cut)?;
        let mut out = Vec::new();
        match method {
            0 => out.extend_from_slice(data),
            8 => {
                flate2::read::DeflateDecoder::new(data).take(f.size + 1).read_to_end(&mut out).map_err(|e| bad(&format!("could not be unpacked: {e}")))?;
            }
            _ => return Err(bad("uses a method VoltGet does not read")),
        }
        if out.len() as u64 != f.size || !hex::encode(Sha256::digest(&out)).eq_ignore_ascii_case(&f.sha256) {
            return Err(ComponentError::Mismatch(f.name.clone()));
        }
        let path = f.name.split('/').fold(to.to_path_buf(), |p, part| p.join(part));
        let io = |e: std::io::Error| ComponentError::Storage(e.to_string());
        std::fs::create_dir_all(path.parent().unwrap_or(to)).map_err(io)?;
        std::fs::write(&path, &out).map_err(io)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if f.name == HelperKind::YtDlp.file().1 { 0o755 } else { 0o644 };
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).map_err(io)?;
        }
    }
    match left.keys().next() {
        Some(missing) => Err(bad(&format!("lacks {missing}"))),
        None => Ok(()),
    }
}

/// Where a kept build's manifest is: beside its folder, which holds the
/// build's own files and nothing else.
fn manifest_path(root: &Path, component: &str, version: &str) -> PathBuf {
    folder(root, component).join(format!("{version}.json"))
}

fn folder(root: &Path, component: &str) -> PathBuf {
    root.join(component)
}

fn read_active(root: &Path, component: &str) -> Active {
    std::fs::read(folder(root, component).join("active.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn write_active(root: &Path, component: &str, a: &Active) -> Result<(), ComponentError> {
    let dir = folder(root, component);
    let tmp = dir.join("active.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(a).unwrap()).map_err(|e| ComponentError::Storage(e.to_string()))?;
    std::fs::rename(&tmp, dir.join("active.json")).map_err(|e| ComponentError::Storage(e.to_string()))
}

/// Install a verified update. `fetch` downloads the archive (the Core's
/// client, with its proxy and policies); `self_test` runs the staged
/// executable with its approval and says whether it works.
pub async fn install<F, Fut, T, TFut>(
    envelope: &[u8],
    key: &TrustedKey,
    app_version: &str,
    root: &Path,
    fetch: F,
    self_test: T,
) -> Result<ComponentManifest, ComponentError>
where
    F: FnOnce(ComponentArchive) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>, String>>,
    T: FnOnce(PathBuf, ApprovedBuild) -> TFut,
    TFut: std::future::Future<Output = Result<(), String>>,
{
    let m = verify(envelope, key)?;
    if semverish(app_version) < semverish(&m.min_app) {
        return Err(ComponentError::NeedsNewerApp(m.min_app));
    }
    let dir = folder(root, &m.component);
    let staging = dir.join(format!("{}.staging", m.version));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|e| ComponentError::Storage(e.to_string()))?;
    let unpacked = async {
        let bytes = fetch(m.archive.clone()).await.map_err(ComponentError::Fetch)?;
        if bytes.len() as u64 != m.archive.size || !hex::encode(Sha256::digest(&bytes)).eq_ignore_ascii_case(&m.archive.sha256) {
            return Err(ComponentError::Mismatch("the archive".into()));
        }
        let (files, to) = (m.files.clone(), staging.clone());
        tokio::task::spawn_blocking(move || unpack(&bytes, &files, &to)).await.map_err(|e| ComponentError::Storage(e.to_string()))?
    }
    .await;
    if let Err(e) = unpacked {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    let (_, exe) = HelperKind::YtDlp.file();
    let build = approval(&m).expect("parse checked the executable is listed");
    if let Err(e) = self_test(staging.join(exe), build).await {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(ComponentError::SelfTest(e));
    }
    let target = dir.join(&m.version);
    let _ = std::fs::remove_dir_all(&target);
    std::fs::rename(&staging, &target).map_err(|e| ComponentError::Storage(e.to_string()))?;
    // The manifest stays with the build: approvals are re-derived from it,
    // verified again, at every start.
    std::fs::write(manifest_path(root, &m.component, &m.version), envelope).map_err(|e| ComponentError::Storage(e.to_string()))?;
    let before = read_active(root, &m.component);
    let previous = before.version.filter(|v| *v != m.version).or(before.previous);
    write_active(root, &m.component, &Active { version: Some(m.version.clone()), previous: previous.clone() })?;
    // Older builds than the one kept for rollback go.
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if e.path().is_dir() && n != m.version && Some(&n) != previous.as_ref() {
                let _ = std::fs::remove_dir_all(e.path());
                let _ = std::fs::remove_file(manifest_path(root, &m.component, &n));
            }
        }
    }
    Ok(m)
}

/// Switch back to the build kept for rollback.
pub fn rollback(root: &Path, component: &str) -> Result<String, ComponentError> {
    let a = read_active(root, component);
    let prev = a.previous.clone().ok_or(ComponentError::NothingToRollBack)?;
    if !folder(root, component).join(&prev).is_dir() {
        return Err(ComponentError::NothingToRollBack);
    }
    write_active(root, component, &Active { version: Some(prev.clone()), previous: a.version })?;
    Ok(prev)
}

/// Go back to the build installed with VoltGet (no component active).
pub fn use_installed(root: &Path, component: &str) -> Result<(), ComponentError> {
    let a = read_active(root, component);
    write_active(root, component, &Active { version: None, previous: a.version })
}

fn approval(m: &ComponentManifest) -> Option<ApprovedBuild> {
    // Approvals live for the process: a handful of builds, each kept once.
    static KNOWN: std::sync::Mutex<Vec<(ComponentManifest, ApprovedBuild)>> = std::sync::Mutex::new(Vec::new());
    let mut known = KNOWN.lock().unwrap();
    if let Some((_, b)) = known.iter().find(|(k, _)| k == m) {
        return Some(*b);
    }
    let (_, exe) = HelperKind::YtDlp.file();
    let f = m.files.iter().find(|f| f.name == exe)?;
    let leak = |s: &str| -> &'static str { Box::leak(s.to_string().into_boxed_str()) };
    let companions: Vec<Companion> =
        m.files.iter().filter(|f| f.name != exe).map(|f| Companion { name: leak(&f.name), sha256: leak(&f.sha256.to_ascii_lowercase()) }).collect();
    let build = ApprovedBuild {
        kind: HelperKind::YtDlp,
        version: leak(&m.version),
        sha256: leak(&f.sha256.to_ascii_lowercase()),
        source: leak(&m.archive.upstream),
        dev_folder: leak(&m.version),
        companions: Box::leak(companions.into_boxed_slice()),
    };
    known.push((m.clone(), build));
    Some(build)
}

/// The approvals installed components add: from each kept build's manifest,
/// whose signature is verified again now. A build whose manifest no longer
/// verifies adds nothing (and so cannot run).
pub fn approvals(root: &Path, key: &TrustedKey) -> Vec<ApprovedBuild> {
    let mut out = Vec::new();
    for component in UPDATABLE {
        let a = read_active(root, component);
        for v in [a.version, a.previous].into_iter().flatten() {
            let Ok(bytes) = std::fs::read(manifest_path(root, component, &v)) else { continue };
            match verify(&bytes, key) {
                Ok(m) if m.version == v => out.extend(approval(&m)),
                _ => tracing::warn!(component, version = v, "an installed site reader's manifest does not verify; it is not used"),
            }
        }
    }
    out
}

/// Where the active component build is, for `Helpers`: ahead of the build
/// installed with VoltGet.
pub struct Components {
    root: PathBuf,
}

impl Components {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn active(&self, component: &str) -> Active {
        read_active(&self.root, component)
    }
}

impl HelperSource for Components {
    fn candidate(&self, kind: HelperKind) -> Option<PathBuf> {
        if kind != HelperKind::YtDlp {
            return None;
        }
        let a = read_active(&self.root, "yt-dlp");
        let (_, exe) = kind.file();
        let p = folder(&self.root, "yt-dlp").join(a.version?).join(exe);
        p.is_file().then_some(p)
    }
}

// ── in the Core ─────────────────────────────────────────────────────────────

/// The site reader as Options › Media shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteReaderStatus {
    /// The build in use when no update is active (installed with VoltGet).
    pub installed: Option<String>,
    /// An update in use, when one is.
    pub active: Option<String>,
    /// A newer one the last check found, not installed yet.
    pub available: Option<String>,
    /// The build "Go back" returns to.
    pub previous: Option<String>,
    /// This build can check for site reader updates (a release channel and
    /// key are configured).
    pub can_update: bool,
}

/// What a check found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", content = "version", rename_all = "snake_case")]
pub enum SiteReaderUpdate {
    /// The newest is the one in use.
    Current(String),
    /// Installed, checked, and now in use.
    Installed(String),
}

impl crate::CoreState {
    fn components_root(&self) -> PathBuf {
        self.config.state_dir.join("components")
    }

    pub async fn site_reader(&self) -> SiteReaderStatus {
        let a = Components::new(self.components_root()).active("yt-dlp");
        let installed = voltget_helpers::resolve::APPROVED.iter().find(|b| b.kind == HelperKind::YtDlp).map(|b| b.version.to_string());
        SiteReaderStatus {
            installed,
            active: a.version,
            previous: a.previous,
            available: self.site_reader_found.lock().unwrap().clone(),
            can_update: crate::media_helpers::update_key(&self.config).is_some() && self.config.updater.as_ref().is_some_and(|u| u.source.is_some()),
        }
    }

    /// The site reader's signed manifest from VoltGet's release channel, if
    /// it is for a newer one than is in use; else the version in use.
    async fn newer_site_reader(&self) -> crate::ApiResult<Result<(Vec<u8>, ComponentManifest), String>> {
        let not = |m: &str| crate::CoreApiError::InvalidRequest(m.to_string());
        let key = crate::media_helpers::update_key(&self.config).ok_or_else(|| not("this build has no update key"))?;
        let addresses = self.media_tool_sources("yt-dlp").into_iter().map(|(url, _)| url).collect();
        let envelope = self.fetch_either(addresses, 64 * 1024, 60).await.map_err(crate::CoreApiError::Engine)?;
        let m = verify(&envelope, &key).map_err(|e| not(&e.to_string()))?;
        let status = self.site_reader().await;
        let in_use = status.active.or(status.installed).unwrap_or_default();
        let newer = semverish(&m.version) > semverish(&in_use);
        *self.site_reader_found.lock().unwrap() = newer.then(|| m.version.clone());
        Ok(if newer { Ok((envelope, m)) } else { Err(in_use) })
    }

    /// Look for a newer site reader without installing it.
    pub async fn check_site_reader(&self) -> crate::ApiResult<Option<String>> {
        Ok(self.newer_site_reader().await?.ok().map(|(_, m)| m.version))
    }

    /// Install the release channel's site reader if it is newer than what is
    /// in use.
    pub async fn update_site_reader(&self) -> crate::ApiResult<SiteReaderUpdate> {
        let not = |m: &str| crate::CoreApiError::InvalidRequest(m.to_string());
        // One at a time: they share a staging folder.
        let _one = self.site_reader_update.lock().await;
        let envelope = match self.newer_site_reader().await? {
            Ok((e, _)) => e,
            Err(in_use) => return Ok(SiteReaderUpdate::Current(in_use)),
        };
        let updater = self.config.updater.as_ref().ok_or_else(|| not("updates are not configured in this build"))?;
        let key = crate::media_helpers::update_key(&self.config).ok_or_else(|| not("this build has no update key"))?;
        let root = self.components_root();
        let temp = self.config.state_dir.join("helper-check");
        let fetch = |a: ComponentArchive| async move {
            let policies: Vec<AssetPolicy> = self.media_tool_sources("yt-dlp").into_iter().map(|(_, p)| p).collect();
            let mut urls = Vec::new();
            for (url, policy) in std::iter::once(a.url).chain(a.mirror_url).zip(&policies) {
                policy.check(&url, ".zip").map_err(|e| e.to_string())?;
                urls.push(url);
            }
            self.fetch_either(urls, a.size, 600).await
        };
        let self_test = |exe: PathBuf, build: ApprovedBuild| self_test(exe, build, temp.clone());
        let installed = install(&envelope, &key, &updater.current_version, &root, fetch, self_test).await.map_err(|e| not(&e.to_string()))?;
        *self.site_reader_found.lock().unwrap() = None;
        self.reload_helpers().await;
        Ok(SiteReaderUpdate::Installed(installed.version))
    }

    /// Where a media tool's manifest is, the source's first, and where each
    /// lets its archive be.
    fn media_tool_sources(&self, component: &str) -> Vec<(String, AssetPolicy)> {
        let file = manifest_file(component);
        let Some(u) = self.config.updater.as_ref() else { return Vec::new() };
        u.source.iter().chain(&u.mirror).filter_map(|s| s.media_tool(&file)).collect()
    }

    /// The first address, or the next when it is unavailable. An answer that
    /// is refused for any other reason is final.
    async fn fetch_either(&self, urls: Vec<String>, max: u64, seconds: u64) -> Result<Vec<u8>, String> {
        let allow_local = self.config.updater.as_ref().is_some_and(|u| u.allow_local);
        let transport = crate::update_job::transport(self.me.clone(), allow_local);
        let mut last = NetFault::Status(404);
        for url in urls {
            match transport.fetch(&url, max, std::time::Duration::from_secs(seconds)).await {
                Err(e) if e.code().is_unavailable() => last = e,
                Err(e) => return Err(e.to_string()),
                Ok(b) => return Ok(b),
            }
        }
        Err(last.to_string())
    }

    /// Back to the build used before the last update, or to the one
    /// installed with VoltGet when there is no earlier update.
    pub async fn roll_back_site_reader(&self) -> crate::ApiResult<SiteReaderStatus> {
        let root = self.components_root();
        if rollback(&root, "yt-dlp").is_err() {
            use_installed(&root, "yt-dlp").map_err(|e| crate::CoreApiError::InvalidRequest(e.to_string()))?;
        }
        self.reload_helpers().await;
        Ok(self.site_reader().await)
    }

    async fn reload_helpers(&self) {
        let folder = self.inner.lock().await.settings.helpers_dir.clone();
        *self.helpers.write().unwrap() =
            crate::media_helpers::helpers_for(self.config.helpers.clone(), folder.as_deref(), &self.config.state_dir, crate::media_helpers::update_key(&self.config).as_ref());
        let _ = self.refresh_media_helpers().await;
    }
}

/// A staged site reader must report its signed version and read a local test
/// page before it is used: run through the same approval check and process
/// confinement as any helper.
async fn self_test(exe: PathBuf, build: ApprovedBuild, temp: PathBuf) -> Result<(), String> {
    use voltget_helpers::resolve::FixedPaths;
    let helpers = voltget_helpers::Helpers::with_approved(Box::new(FixedPaths([(HelperKind::YtDlp, exe)].into_iter().collect())), temp.join("component-test"), vec![build]);
    let bin = helpers.resolve(HelperKind::YtDlp).await.map_err(|e| e.to_string())?;
    let dir = temp.join("component-page");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let page = dir.join("self-test.html");
    std::fs::write(&page, "<!doctype html><title>VoltGet self-test</title><video src=\"https://voltget.invalid/self-test.mp4\"></video>").map_err(|e| e.to_string())?;
    let url = url::Url::from_file_path(&page).map_err(|_| "test page path".to_string())?;
    let args: Vec<std::ffi::OsString> = ["--ignore-config", "--no-plugin-dirs", "--no-remote-components", "--no-js-runtimes", "--no-update", "--no-cache-dir", "--enable-file-urls", "-J", "--"]
        .iter()
        .map(Into::into)
        .chain(std::iter::once(url.as_str().into()))
        .collect();
    let opts = voltget_helpers::RunOptions::new(dir.join("tmp"), std::time::Duration::from_secs(120), std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let out = voltget_helpers::process::run_binary(&bin, &args, &opts).await.map_err(|e| e.to_string())?;
    let _ = std::fs::remove_dir_all(&dir);
    if !out.success() {
        return Err(format!("it could not read the test page: {}", out.stderr_tail.lines().last().unwrap_or("")));
    }
    let x = voltget_helpers::ytdlp::parse(&out.stdout).map_err(|e| e.to_string())?;
    if x.formats.is_empty() {
        return Err("it found no video on the test page".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use voltget_update::testing::TestSigner;

    const DEEP: &str = "_internal/a/b.pyd";

    fn exe(n: u8) -> Vec<u8> {
        let mut b = b"MZ".to_vec();
        b.resize(4096, n);
        b
    }

    /// A zip as Python writes one: deflated, with a folder entry.
    fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let (mut out, mut dir) = (Vec::new(), Vec::new());
        for (name, body) in files {
            let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            z.write_all(body).unwrap();
            let z = z.finish().unwrap();
            let method: u16 = if name.ends_with('/') { 0 } else { 8 };
            let packed = if method == 8 { &z[..] } else { &[] };
            let mut common = vec![20, 0, 0, 0];
            common.extend(method.to_le_bytes());
            common.extend([0; 8]);
            common.extend((packed.len() as u32).to_le_bytes());
            common.extend((body.len() as u32).to_le_bytes());
            common.extend((name.len() as u16).to_le_bytes());
            common.extend([0, 0]);
            let at = out.len() as u32;
            out.extend(b"PK\x03\x04");
            out.extend(&common);
            out.extend(name.as_bytes());
            out.extend(packed);
            dir.extend(b"PK\x01\x02\x14\x00");
            dir.extend(&common);
            dir.extend([0; 10]);
            dir.extend(at.to_le_bytes());
            dir.extend(name.as_bytes());
        }
        let at = out.len() as u32;
        out.extend(&dir);
        out.extend(b"PK\x05\x06\0\0\0\0");
        out.extend((files.len() as u16).to_le_bytes());
        out.extend((files.len() as u16).to_le_bytes());
        out.extend((dir.len() as u32).to_le_bytes());
        out.extend(at.to_le_bytes());
        out.extend([0, 0]);
        out
    }

    fn build(n: u8) -> (Vec<u8>, serde_json::Value) {
        let (exe_name, body) = (HelperKind::YtDlp.file().1, exe(n));
        let deep = vec![n; 5000];
        let z = zip(&[("_internal/", b""), (exe_name, &body), (DEEP, &deep)]);
        let of = |name: &str, b: &[u8]| serde_json::json!({ "name": name, "size": b.len(), "sha256": hex::encode(Sha256::digest(b)) });
        (z, serde_json::json!([of(exe_name, &body), of(DEEP, &deep)]))
    }

    fn manifest(version: &str, z: &[u8], files: serde_json::Value, min_app: &str) -> serde_json::Value {
        serde_json::json!({
            "schema": 1, "component": "yt-dlp", "platform": std::env::consts::OS, "arch": std::env::consts::ARCH,
            "version": version, "min_app": min_app, "files": files,
            "archive": { "url": "https://get.example.com/media-tools/y.zip", "size": z.len(), "sha256": hex::encode(Sha256::digest(z)), "upstream": "https://example.com/y.zip" }
        })
    }

    fn publish(s: &TestSigner, m: &serde_json::Value, signed_version: &str) -> Vec<u8> {
        let text = m.to_string();
        let comment = format!("component:yt-dlp-{}-{}\tversion:{signed_version}", std::env::consts::OS, std::env::consts::ARCH);
        serde_json::json!({ "signature": s.sign_with_comment(text.as_bytes(), &comment), "payload": text }).to_string().into_bytes()
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("voltget-components-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A version names the folder a build is staged and kept in: `.` or `..`
    /// would put it in the component's folder or its parent, and a trailing
    /// dot is trimmed by Windows (found by the Final Proof Pack's fuzzer; a
    /// manifest still needs the release key's signature to be installed).
    #[test]
    fn a_version_that_is_a_path_step_is_refused() {
        let (z, files) = build(1);
        let ok = |v: &str, app: &str| parse(manifest(v, &z, files.clone(), app).to_string().as_bytes()).is_ok();
        for v in [".", "..", "...", "-", "1.0.", "2026.10.01.", "active"] {
            assert!(!ok(v, "1.0.0"), "version {v:?}");
            assert!(!ok("2026.10.01", v), "min_app {v:?}");
        }
        assert!(ok("2026.10.01", "1.0.0") && ok("2026.10.01-2", "1.0.0-rc.1"));
    }

    #[tokio::test]
    async fn a_signed_update_is_installed_after_its_self_test_and_can_be_rolled_back() {
        let s = TestSigner::generate();
        let root = scratch("install");
        for (n, version) in [(1u8, "2026.10.01"), (2, "2026.11.05")] {
            let (z, files) = build(n);
            let e = publish(&s, &manifest(version, &z, files, "1.0.0"), version);
            let installed = install(&e, &s.key(), "1.0.0", &root, |_| async move { Ok(z) }, |path, build| async move {
                assert!(path.is_file() && path.parent().unwrap().join("_internal").join("a").join("b.pyd").is_file());
                assert_eq!((build.version, build.companions.len(), build.companions[0].name), (version, 1, DEEP));
                Ok(())
            })
            .await
            .unwrap();
            assert_eq!(installed.version, version);
        }
        let src = Components::new(&root);
        assert_eq!(src.active("yt-dlp"), Active { version: Some("2026.11.05".into()), previous: Some("2026.10.01".into()) });
        let exe = src.candidate(HelperKind::YtDlp).unwrap();
        assert!(exe.ends_with(std::path::Path::new("2026.11.05").join(HelperKind::YtDlp.file().1)));
        // Nothing of VoltGet's own in the build's folder: it is checked for
        // files nobody approved.
        assert_eq!(std::fs::read_dir(exe.parent().unwrap()).unwrap().count(), 2);
        // Approvals: both kept builds, from manifests verified again.
        let approved = approvals(&root, &s.key());
        assert_eq!(approved.len(), 2);
        assert!(approved.iter().all(|b| b.kind == HelperKind::YtDlp));
        // Rollback, then back to the build installed with VoltGet.
        assert_eq!(rollback(&root, "yt-dlp").unwrap(), "2026.10.01");
        assert!(src.candidate(HelperKind::YtDlp).unwrap().to_string_lossy().contains("2026.10.01"));
        use_installed(&root, "yt-dlp").unwrap();
        assert!(src.candidate(HelperKind::YtDlp).is_none());
        // A manifest tampered with after install no longer approves anything.
        let kept = manifest_path(&root, "yt-dlp", "2026.10.01");
        let text = std::fs::read_to_string(&kept).unwrap();
        std::fs::write(&kept, text.replace("example.com/y.zip", "example.com/z.zip")).unwrap();
        rollback(&root, "yt-dlp").unwrap();
        assert!(approvals(&root, &s.key()).iter().all(|b| b.version != "2026.10.01"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// The official build through the real steps (docs/UPDATER.md, section 5): the zip yt-dlp publishes, described by
    /// scripts/media-tool-payload.py, signed by `release_sign tool` with a test key. Set VOLTGET_QA_TOOL_ZIP,
    /// VOLTGET_QA_TOOL_MANIFEST and VOLTGET_QA_TOOL_PUB to the three files.
    #[tokio::test]
    #[ignore = "needs the official zip, signed with a test key"]
    async fn the_official_build_updates_reads_the_test_page_and_rolls_back() {
        let file = |name: &str| std::fs::read(std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set"))).unwrap();
        let (zip, envelope) = (file("VOLTGET_QA_TOOL_ZIP"), file("VOLTGET_QA_TOOL_MANIFEST"));
        let key = TrustedKey::from_tauri(std::str::from_utf8(&file("VOLTGET_QA_TOOL_PUB")).unwrap().trim()).unwrap();
        let root = scratch("official");
        let run = |zip: Vec<u8>, temp: PathBuf| install(&envelope, &key, "1.0.0", &root, |_| async move { Ok(zip) }, move |exe, build| self_test(exe, build, temp));
        let mut cut = zip.clone();
        let middle = cut.len() / 2;
        cut[middle] ^= 1;
        assert!(matches!(run(cut, root.join("t0")).await, Err(ComponentError::Mismatch(_))));
        assert!(Components::new(&root).active("yt-dlp").version.is_none());
        let m = run(zip, root.join("t1")).await.unwrap();
        let exe = Components::new(&root).candidate(HelperKind::YtDlp).unwrap();
        // As at each later start: approved from the kept manifest, and run.
        let build = approvals(&root, &key).pop().unwrap();
        assert_eq!((build.version, build.companions.len() + 1), (&m.version[..], m.files.len()));
        self_test(exe.clone(), build, root.join("t2")).await.unwrap();
        // One file nobody approved beside it, and it is not run.
        std::fs::write(exe.parent().unwrap().join("_internal").join("extra.dll"), b"MZ").unwrap();
        assert!(self_test(exe, approvals(&root, &key).pop().unwrap(), root.join("t3")).await.is_err());
        use_installed(&root, "yt-dlp").unwrap();
        assert!(Components::new(&root).candidate(HelperKind::YtDlp).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn what_is_not_exactly_what_voltget_signed_is_refused() {
        const V: &str = "2026.12.01";
        let (s, other, root) = (TestSigner::generate(), TestSigner::generate(), scratch("refuse"));
        let (z, files) = build(7);
        let m = manifest(V, &z, files.clone(), "1.0.0");
        let good = publish(&s, &m, V);
        let go = |e: Vec<u8>, z: Vec<u8>, works: bool| {
            let (key, root) = (s.key(), root.clone());
            async move { install(&e, &key, "1.0.0", &root, |_| async move { Ok(z) }, |_, _| async move { if works { Ok(()) } else { Err("no formats".into()) } }).await }
        };
        // Another key; a genuine signature for another version.
        assert!(matches!(go(publish(&other, &m, V), z.clone(), true).await, Err(ComponentError::Signature(_))));
        assert!(matches!(go(publish(&s, &m, "2026.01.01"), z.clone(), true).await, Err(ComponentError::Signature(_))));
        // For a newer VoltGet.
        let newer = publish(&s, &manifest(V, &z, files.clone(), "2.0.0"), V);
        assert_eq!(go(newer, z.clone(), true).await.unwrap_err(), ComponentError::NeedsNewerApp("2.0.0".into()));
        // A download that is not the archive described.
        assert!(matches!(go(good.clone(), build(8).0, true).await, Err(ComponentError::Mismatch(_))));
        // An archive with a file too many, one too few, or another content.
        let name = HelperKind::YtDlp.file().1;
        let (body, deep) = (exe(7), vec![7u8; 5000]);
        for z in [
            zip(&[(name, &body), (DEEP, &deep), ("_internal/extra.pyd", b"x")]),
            zip(&[(name, &body)]),
            zip(&[(name, &body), (DEEP, &[8u8; 5000])]),
            zip(&[(name, &body), (DEEP, &[7u8; 5001])]),
        ] {
            let e = publish(&s, &manifest(V, &z, files.clone(), "1.0.0"), V);
            assert!(matches!(go(e, z, true).await, Err(ComponentError::Mismatch(_))));
        }
        // A build that fails its self-test is never switched on.
        assert!(matches!(go(good, z.clone(), false).await, Err(ComponentError::SelfTest(_))));
        assert_eq!(Components::new(&root).active("yt-dlp"), Active::default());
        assert_eq!(std::fs::read_dir(root.join("yt-dlp")).unwrap().count(), 0, "nothing is left behind");
        // Shape.
        for (at, v) in [
            ("/schema", 2.into()),
            ("/component", "ffmpeg".into()),
            ("/platform", "plan9".into()),
            ("/archive/url", "http://x.example/a".into()),
            ("/archive/sha256", "0".into()),
            ("/files/1/name", "..\\yt-dlp.exe".into()),
            ("/files/1/name", "_internal/../../x".into()),
            ("/files/1/name", "C:/x".into()),
            ("/files/1/name", name.to_uppercase().into()),
        ] {
            let mut bad: serde_json::Value = m.clone();
            *bad.pointer_mut(at).unwrap() = v;
            assert!(matches!(parse(bad.to_string().as_bytes()), Err(ComponentError::Invalid(_))), "{at}: {bad}");
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
