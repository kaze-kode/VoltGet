// SPDX-License-Identifier: AGPL-3.0-only
//! Providers (B4): who can turn an address into something VoltGet can
//! download, and on what terms. See `docs/PROVIDERS.md`.
//!
//! Two kinds today, one registry:
//!
//! * **Built in:** the debrid account (`voltget-debrid`), described by the
//!   capabilities it reports.
//! * **External URL resolvers:** a program the user installs in its own
//!   folder under `state/providers/<id>/` with a `provider.json`, and turns
//!   on. It runs **out of process**, one short run per address: started
//!   with an argument list (never a command line), with a cleared
//!   environment, handed one JSON line on standard input holding nothing
//!   but the address, and read for one JSON line of at most 64 KiB on
//!   standard output within its timeout, then killed if it has not gone. A
//!   crash, a hang, garbage or an answer that is not an http(s) address
//!   fails that one resolution; VoltGet carries on. A provider never sees a
//!   cookie, a login, a header or a token, and what it answers is fetched
//!   with no credentials, refusing addresses inside this computer.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{ApiResult, CoreApiError, CoreState};

/// The provider contract this VoltGet speaks.
pub const PROVIDER_API_VERSION: u32 = 1;
/// The most a provider may answer.
pub const MAX_ANSWER: usize = 64 * 1024;
pub const MANIFEST: &str = "provider.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Debrid,
    UrlResolver,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProviderHealth {
    Ready,
    /// Installed, not turned on.
    Disabled,
    /// A built-in provider with no account connected.
    NotConnected,
    /// Its last run failed; `reason` says how.
    Failing { reason: String },
    /// Its manifest or program is not usable.
    Broken { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderPermissions {
    /// The hosts whose addresses it is asked about.
    pub hosts: Vec<String>,
    /// It holds a secret (an account token). Never true for an external one.
    pub holds_secret: bool,
    /// It runs a program of its own.
    pub runs_program: bool,
}

/// What the UI and the local API show about a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDescriptor {
    pub id: String,
    pub name: String,
    pub version: String,
    pub api_version: u32,
    pub kind: ProviderKind,
    pub capabilities: Vec<String>,
    pub permissions: ProviderPermissions,
    pub health: ProviderHealth,
    pub timeout_secs: u32,
    pub builtin: bool,
    pub enabled: bool,
}

/// An external provider's `provider.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub api_version: u32,
    pub kind: ProviderKind,
    /// The program, relative to the provider's own folder.
    pub program: String,
    pub hosts: Vec<String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u32,
}

fn default_timeout() -> u32 {
    10
}

/// An external provider found on disk.
#[derive(Debug, Clone)]
pub struct Installed {
    pub dir: PathBuf,
    pub manifest: Result<Manifest, String>,
}

impl Installed {
    fn program(&self) -> Result<PathBuf, String> {
        let m = self.manifest.as_ref().map_err(Clone::clone)?;
        program_path(&self.dir, &m.program)
    }
}

/// The program a manifest names: inside the provider's folder, an .exe,
/// present. Never a path out of it.
pub fn program_path(dir: &Path, program: &str) -> Result<PathBuf, String> {
    let rel = Path::new(program);
    if program.is_empty() || rel.is_absolute() || rel.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
        return Err("the program must be a file inside the provider's folder".into());
    }
    if !program.to_ascii_lowercase().ends_with(".exe") {
        return Err("the program must be an .exe".into());
    }
    let full = dir.join(rel);
    if !full.is_file() {
        return Err("the program is not there".into());
    }
    Ok(full)
}

/// Check a manifest's own fields.
pub fn validate(m: &Manifest, dir_name: &str) -> Result<(), String> {
    let id_ok = !m.id.is_empty() && m.id.len() <= 40 && m.id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if !id_ok || m.id != dir_name {
        return Err("the id must be lower case letters, digits, - or _, and the provider's folder must have its name".into());
    }
    if m.id == "real_debrid" {
        return Err("that id is VoltGet's own".into());
    }
    if m.api_version != PROVIDER_API_VERSION {
        return Err(format!("made for provider contract {}; this VoltGet speaks {PROVIDER_API_VERSION}", m.api_version));
    }
    if m.kind != ProviderKind::UrlResolver {
        return Err("only URL resolvers can be installed".into());
    }
    if m.hosts.is_empty() || m.hosts.len() > 64 || m.hosts.iter().any(|h| h.is_empty() || h.contains(['/', ':', ' ', '*'])) {
        return Err("a provider names the hosts it serves, such as files.example.com".into());
    }
    if !(1..=60).contains(&m.timeout_secs) {
        return Err("the timeout is 1 to 60 seconds".into());
    }
    if m.name.trim().is_empty() || m.name.len() > 80 || m.version.len() > 40 {
        return Err("a provider needs a name and a version".into());
    }
    Ok(())
}

/// Every external provider under `root`, in folder order.
pub fn discover(root: &Path) -> Vec<Installed> {
    let mut out: Vec<Installed> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| {
            let dir = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            let manifest = std::fs::read(dir.join(MANIFEST))
                .map_err(|_| "it has no provider.json".to_string())
                .and_then(|b| if b.len() > 64 * 1024 { Err("its provider.json is too large".to_string()) } else { Ok(b) })
                .and_then(|b| serde_json::from_slice::<Manifest>(&b).map_err(|e| format!("its provider.json is not valid: {e}")))
                .and_then(|m| validate(&m, &name).map(|_| m));
            Installed { dir, manifest }
        })
        .collect();
    out.sort_by(|a, b| a.dir.cmp(&b.dir));
    out
}

/// What a resolver answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
}

#[derive(Debug, Serialize)]
struct ResolveRequest<'a> {
    api_version: u32,
    op: &'static str,
    url: &'a str,
}

#[derive(Debug, Deserialize)]
struct ResolveAnswer {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    file_name: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

/// Run a resolver once for `url`. Bounded in time and output; the process
/// is killed on the way out whatever happened.
pub async fn run_resolver(program: &Path, url: &str, timeout: Duration) -> Result<Resolved, String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.arg("--voltget-provider")
        .arg(PROVIDER_API_VERSION.to_string())
        .env_clear()
        .current_dir(program.parent().unwrap_or(Path::new(".")))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    // What a Windows program needs to start at all, and nothing else.
    for keep in ["SystemRoot", "SystemDrive", "windir"] {
        if let Some(v) = std::env::var_os(keep) {
            cmd.env(keep, v);
        }
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| format!("it could not be started: {e}"))?;
    // It and anything it starts end together, whether it answers or not
    // (dropping the job closes it, which ends them all).
    let job = voltget_helpers::process::job::Job::contain(&child);
    let run = async {
        let mut line = serde_json::to_vec(&ResolveRequest { api_version: PROVIDER_API_VERSION, op: "resolve", url }).map_err(|e| e.to_string())?;
        line.push(b'\n');
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&line).await.map_err(|e| format!("it did not take the request: {e}"))?;
        }
        let mut out = Vec::new();
        let stdout = child.stdout.take().ok_or("it has no output")?;
        stdout.take(MAX_ANSWER as u64 + 1).read_to_end(&mut out).await.map_err(|e| format!("its answer could not be read: {e}"))?;
        if out.len() > MAX_ANSWER {
            return Err("its answer is longer than 64 KiB".to_string());
        }
        Ok::<Vec<u8>, String>(out)
    };
    let out = match tokio::time::timeout(timeout, run).await {
        Ok(r) => r,
        Err(_) => Err(format!("it did not answer within {} s", timeout.as_secs())),
    };
    job.terminate();
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    drop(job);
    let out = out?;
    let text = String::from_utf8(out).map_err(|_| "its answer is not text".to_string())?;
    let first = text.lines().find(|l| !l.trim().is_empty()).ok_or("it answered nothing")?;
    let answer: ResolveAnswer = serde_json::from_str(first).map_err(|e| format!("its answer is not valid: {e}"))?;
    if let Some(err) = answer.error {
        return Err(format!("it refused: {}", err.chars().take(200).collect::<String>()));
    }
    let resolved = answer.url.ok_or("its answer has no address")?;
    let parsed = url::Url::parse(&resolved).map_err(|_| "its answer is not an address".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none_or(str::is_empty) {
        return Err("it answered with something other than an http or https address".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("it answered with an address carrying a login".into());
    }
    let file_name = answer.file_name.map(|n| voltget_core::naming::sanitise_file_name(&n)).filter(|n| !n.is_empty());
    Ok(Resolved { url: resolved, file_name })
}

/// Live state of the external providers: last failures, by id.
#[derive(Debug, Default)]
pub(crate) struct ProviderState {
    pub(crate) failing: BTreeMap<String, String>,
}

/// Host names are compared without case: a manifest that writes
/// `Files.Example.com` serves `files.example.com`.
fn host_matches(host: &str, hosts: &[String]) -> bool {
    let host = host.to_ascii_lowercase();
    hosts.iter().map(|h| h.trim_end_matches('.').to_ascii_lowercase()).any(|h| host == h || host.ends_with(&format!(".{h}")))
}

impl CoreState {
    fn providers_dir(&self) -> PathBuf {
        self.config.state_dir.join("providers")
    }

    /// Where installed providers live (`state/providers`).
    pub fn providers_folder(&self) -> PathBuf {
        self.providers_dir()
    }

    /// Every provider, built in and installed, and how each stands.
    pub async fn providers(&self) -> Vec<ProviderDescriptor> {
        let (enabled, debrid) = {
            let inner = self.inner.lock().await;
            (inner.settings.providers_enabled.clone(), inner.debrid.secret.is_some())
        };
        let caps = voltget_debrid::realdebrid::capabilities();
        let mut capabilities = Vec::new();
        for (on, name) in [(caps.unrestrict_links, "unrestrict_links"), (caps.torrents, "torrents"), (caps.cached_lookup, "cached_lookup"), (caps.file_selection, "file_selection"), (caps.host_list, "host_list")] {
            if on {
                capabilities.push(name.to_string());
            }
        }
        let mut out = vec![ProviderDescriptor {
            id: "real_debrid".into(),
            name: "Real-Debrid".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            api_version: PROVIDER_API_VERSION,
            kind: ProviderKind::Debrid,
            capabilities,
            permissions: ProviderPermissions { hosts: vec!["api.real-debrid.com".into()], holds_secret: true, runs_program: false },
            health: if debrid { ProviderHealth::Ready } else { ProviderHealth::NotConnected },
            timeout_secs: 30,
            builtin: true,
            enabled: debrid,
        }];
        let failing = self.provider_state.lock().unwrap().failing.clone();
        for p in discover(&self.providers_dir()) {
            let name = p.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            match (p.manifest.clone(), p.program()) {
                (Ok(m), Ok(_)) => {
                    let on = enabled.contains(&m.id);
                    let m = &m;
                    out.push(ProviderDescriptor {
                        id: m.id.clone(),
                        name: m.name.clone(),
                        version: m.version.clone(),
                        api_version: m.api_version,
                        kind: m.kind,
                        capabilities: vec!["resolve".into()],
                        permissions: ProviderPermissions { hosts: m.hosts.clone(), holds_secret: false, runs_program: true },
                        health: match (on, failing.get(&m.id)) {
                            (false, _) => ProviderHealth::Disabled,
                            (true, Some(reason)) => ProviderHealth::Failing { reason: reason.clone() },
                            (true, None) => ProviderHealth::Ready,
                        },
                        timeout_secs: m.timeout_secs,
                        builtin: false,
                        enabled: on,
                    });
                }
                (Err(reason), _) | (Ok(_), Err(reason)) => out.push(ProviderDescriptor {
                    id: name.clone(),
                    name,
                    version: String::new(),
                    api_version: 0,
                    kind: ProviderKind::UrlResolver,
                    capabilities: Vec::new(),
                    permissions: ProviderPermissions { hosts: Vec::new(), holds_secret: false, runs_program: true },
                    health: ProviderHealth::Broken { reason: reason.clone() },
                    timeout_secs: 0,
                    builtin: false,
                    enabled: false,
                }),
            }
        }
        out
    }

    /// Turn an installed provider on or off. Only a provider whose manifest
    /// and program are usable can be turned on.
    pub async fn set_provider_enabled(&self, id: &str, enabled: bool) -> ApiResult<()> {
        if enabled {
            let ok = discover(&self.providers_dir()).into_iter().any(|p| p.manifest.as_ref().is_ok_and(|m| m.id == id) && p.program().is_ok());
            if !ok {
                return Err(CoreApiError::InvalidRequest("there is no usable provider with that id".into()));
            }
        }
        {
            let mut inner = self.inner.lock().await;
            let list = &mut inner.settings.providers_enabled;
            list.retain(|p| p != id);
            if enabled {
                list.push(id.to_string());
            }
        }
        self.provider_state.lock().unwrap().failing.remove(id);
        self.changed().await
    }

    /// Ask the first enabled resolver that serves `url`'s host. `None` when
    /// none does; an error when one does and failed.
    pub(crate) async fn resolve_with_provider(&self, url: &str) -> Option<Result<(String, Resolved), String>> {
        let host = crate::rules::host_of(url)?;
        let enabled = self.inner.lock().await.settings.providers_enabled.clone();
        if enabled.is_empty() {
            return None;
        }
        let found = discover(&self.providers_dir()).into_iter().find_map(|p| {
            let m = p.manifest.as_ref().ok()?;
            (enabled.contains(&m.id) && host_matches(&host, &m.hosts)).then(|| (m.clone(), p.program()))
        })?;
        let (m, program) = found;
        let result = match program {
            Ok(program) => run_resolver(&program, url, Duration::from_secs(u64::from(m.timeout_secs))).await,
            Err(e) => Err(e),
        };
        let mut state = self.provider_state.lock().unwrap();
        match &result {
            Ok(_) => {
                state.failing.remove(&m.id);
            }
            Err(e) => {
                state.failing.insert(m.id.clone(), e.clone());
            }
        }
        Some(result.map(|r| (m.id, r)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manifests_hosts_match_without_case() {
        let hosts = vec!["Files.Example.COM.".to_string()];
        assert!(host_matches("files.example.com", &hosts));
        assert!(host_matches("DL.files.example.com", &hosts));
        assert!(!host_matches("badfiles.example.com", &hosts));
    }

    fn manifest(id: &str) -> Manifest {
        Manifest {
            id: id.into(),
            name: "Example".into(),
            version: "1.0".into(),
            api_version: 1,
            kind: ProviderKind::UrlResolver,
            program: "resolver.exe".into(),
            hosts: vec!["files.example.com".into()],
            timeout_secs: 10,
        }
    }

    #[test]
    fn a_manifest_must_name_itself_and_its_hosts() {
        assert!(validate(&manifest("example"), "example").is_ok());
        assert!(validate(&manifest("example"), "other-folder").is_err());
        assert!(validate(&manifest("Example"), "Example").is_err());
        assert!(validate(&manifest("real_debrid"), "real_debrid").is_err());
        let mut m = manifest("example");
        m.hosts = vec!["*.example.com".into()];
        assert!(validate(&m, "example").is_err());
        m = manifest("example");
        m.api_version = 2;
        assert!(validate(&m, "example").is_err());
        m = manifest("example");
        m.kind = ProviderKind::Debrid;
        assert!(validate(&m, "example").is_err());
    }

    #[test]
    fn a_program_never_comes_from_outside_its_folder() {
        let dir = std::env::temp_dir().join(format!("voltget-provider-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("resolver.exe"), b"MZ").unwrap();
        assert!(program_path(&dir, "resolver.exe").is_ok());
        for bad in ["..\\resolver.exe", "C:\\Windows\\System32\\cmd.exe", "sub\\..\\resolver.exe", "resolver.bat", "", "missing.exe"] {
            assert!(program_path(&dir, bad).is_err(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn hosts_match_themselves_and_below() {
        let hosts = vec!["example.com".to_string()];
        assert!(host_matches("example.com", &hosts));
        assert!(host_matches("dl.example.com", &hosts));
        assert!(!host_matches("badexample.com", &hosts));
    }
}
