// SPDX-License-Identifier: AGPL-3.0-only
//! Makes and signs what VoltGet's updater reads. Runs on the owner's own PC:
//! it is the only program that reads the private key, and it sends nothing.
//!
//! ```text
//! cargo run --release -p voltget-update --features sign --example release_sign -- keygen --out <folder>
//!
//! … app  --key voltget.key --target windows-x86_64 --version 1.0.1 --build <revision> \
//!        --github Kaze-Kode/VoltGet --site https://voltget.kazekode.com --tag v1.0.1 \
//!        --notes notes.txt --package VoltGet_1.0.1_x64-setup.exe [--package …] \
//!        [--build-number 9] --out <folder>
//!
//! … tool --key voltget.key --payload yt-dlp-windows-x86_64.payload.json --out <folder>
//! ```
//!
//! `app` writes `<target>.json`. `tool` signs a media tool's payload, made by
//! `scripts/media-tool-payload.py`. The key's password is asked for on the
//! screen. `--no-password` is for a throwaway test key only.
//! Before it writes anything, it reads it back as VoltGet will.
//! See `docs/UPDATER.md`.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde_json::{json, Value};
use sha2::Digest;
use voltget_update::manifest::{self, Rules, Target};
use voltget_update::source::{DistributionSite, GitHubReleases, UpdateSource};
use voltget_update::verify::{verify_component, verify_file};
use voltget_update::{AppVersion, Channel, TrustedKey};

type Res<T> = Result<T, Box<dyn std::error::Error>>;

const TARGETS: [Target; 5] =
    [Target::WINDOWS_X64, Target::LINUX_X64_DEB, Target::LINUX_X64_TAR, Target::ANDROID_ARM64, Target::ANDROID_X64];

struct Args(Vec<String>);

impl Args {
    fn all(&self, name: &str) -> Vec<String> {
        self.0.windows(2).filter(|w| w[0] == name).map(|w| w[1].clone()).collect()
    }
    fn get(&self, name: &str) -> Option<String> {
        self.all(name).into_iter().next()
    }
    fn need(&self, name: &str) -> Res<String> {
        self.get(name).ok_or_else(|| format!("{name} is missing").into())
    }
    fn flag(&self, name: &str) -> bool {
        self.0.iter().any(|a| a == name)
    }
}

fn b64(s: String) -> String {
    base64::engine::general_purpose::STANDARD.encode(s)
}

struct Signer {
    sk: minisign::SecretKey,
    pk: minisign::PublicKey,
    key: TrustedKey,
}

impl Signer {
    fn load(a: &Args) -> Res<Self> {
        let text = std::fs::read_to_string(a.need("--key")?)?;
        let sealed = minisign::SecretKeyBox::from_string(&text)?;
        // `None` asks on the screen, without showing what is typed.
        let sk = sealed.into_secret_key(a.flag("--no-password").then(String::new))?;
        let pk = minisign::PublicKey::from_secret_key(&sk)?;
        let key = TrustedKey::from_tauri(&b64(pk.to_box()?.into_string()))?;
        Ok(Self { sk, pk, key })
    }

    fn sign(&self, data: impl std::io::Read, comment: &str) -> Res<String> {
        Ok(b64(minisign::sign(Some(&self.pk), &self.sk, data, Some(comment), Some("VoltGet release"))?.into_string()))
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `2026-10-01T12:00:00Z` (days to a date: Howard Hinnant's civil_from_days).
fn iso(t: u64) -> String {
    let (days, s) = ((t / 86_400) as i64 + 719_468, t % 86_400);
    let (era, doe) = (days / 146_097, days % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

fn write_new(path: &Path, bytes: &[u8]) -> Res<()> {
    use std::io::Write;
    std::fs::OpenOptions::new().write(true).create_new(true).open(path).map_err(|e| format!("{}: {e}", path.display()))?.write_all(bytes)?;
    Ok(())
}

fn keygen(a: &Args) -> Res<()> {
    let out = PathBuf::from(a.need("--out")?);
    let (secret, public) = (out.join("voltget-update.key"), out.join("voltget-update.pub"));
    if secret.exists() || public.exists() {
        return Err(format!("{} already holds a key; it is never replaced", out.display()).into());
    }
    let pair = match a.flag("--no-password") {
        // the "unencrypted" call writes a key without its checksum, which nothing can load again
        true => minisign::KeyPair::generate_encrypted_keypair(Some(String::new()))?,
        false => minisign::KeyPair::generate_encrypted_keypair(None)?,
    };
    write_new(&secret, pair.sk.to_box(Some("VoltGet update key: keep private"))?.into_string().as_bytes())?;
    let public_text = b64(pair.pk.to_box()?.into_string());
    write_new(&public, public_text.as_bytes())?;
    println!("Private key: {}  (keep it, and a copy elsewhere; never send it)", secret.display());
    println!("Public key:  {}", public.display());
    println!("{public_text}");
    Ok(())
}

fn app(a: &Args) -> Res<()> {
    let id = a.need("--target")?;
    let version = a.need("--version")?;
    AppVersion::parse(&version).map_err(|e| format!("--version: {e}"))?;
    let github = GitHubReleases::parse(&a.need("--github")?)?;
    let site_address = a.need("--site")?;
    let site = DistributionSite::new(&site_address)?;
    let tag = a.need("--tag")?;
    let build_number: Option<u64> = a.get("--build-number").map(|n| n.parse()).transpose()?;
    if id.starts_with("android") && build_number.is_none() {
        return Err("Android needs --build-number, the version code".into());
    }
    let notes = a.get("--notes").map(std::fs::read_to_string).transpose()?.unwrap_or_default();
    let files = a.all("--package");
    if files.is_empty() {
        return Err("--package is missing".into());
    }
    let signer = Signer::load(a)?;
    let mut packages = Vec::new();
    let mut described: Vec<(Target, String)> = Vec::new();
    for file in &files {
        let name = Path::new(file).file_name().and_then(|n| n.to_str()).ok_or("--package has no name")?;
        let target = *TARGETS.iter().find(|t| t.id() == id && name.ends_with(t.suffix)).ok_or_else(|| format!("{name} is not a package for {id}"))?;
        if !name.contains(&version) {
            return Err(format!("{name} does not name version {version}").into());
        }
        let bytes = std::fs::read(file)?;
        let signature = signer.sign(&bytes[..], &format!("timestamp:{}\tfile:{name}\tversion:{version}", now()))?;
        let sha256: String = sha2::Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
        println!("{name}\n  {} bytes, SHA-256 {sha256}", bytes.len());
        packages.push(json!({
            "format": target.format,
            "url": format!("https://github.com/{}/releases/download/{tag}/{name}", a.need("--github")?),
            "mirror_url": format!("{}/downloads/{tag}/{name}", site_address.trim_end_matches('/')),
            "size": bytes.len(), "sha256": sha256, "signature": signature,
        }));
        described.push((target, file.clone()));
    }
    let payload = json!({
        "schema": manifest::SCHEMA, "product": "VoltGet", "channel": Channel::Stable.id(),
        "platform": described[0].0.platform, "arch": described[0].0.arch, "serial": now(), "version": version,
        "build": a.get("--build"), "build_number": build_number, "released": iso(now()), "notes": notes.trim(), "packages": packages,
    })
    .to_string();
    let signature = signer.sign(payload.as_bytes(), &format!("component:{}\tversion:{version}", described[0].0.component()))?;
    let envelope = serde_json::to_vec(&json!({ "payload": payload, "signature": signature }))?;
    // As each installation will read it.
    for (target, file) in &described {
        let rules = Rules { target: *target, channel: "stable", primary: github.asset_policy(), mirror: Some(site.asset_policy()) };
        let r = manifest::read(&envelope, &rules, &signer.key)?;
        verify_file(&mut std::fs::File::open(file)?, &r.asset.signature, &signer.key, &r.version, target.magic)?;
    }
    finish(a, &format!("{id}.json"), &envelope)
}

fn tool(a: &Args) -> Res<()> {
    let payload = std::fs::read_to_string(a.need("--payload")?)?;
    let v: Value = serde_json::from_str(&payload)?;
    let s = |k: &str| v[k].as_str().map(str::to_string).ok_or_else(|| format!("the payload has no {k}"));
    let (id, version) = (format!("{}-{}-{}", s("component")?, s("platform")?, s("arch")?), s("version")?);
    let signer = Signer::load(a)?;
    let signature = signer.sign(payload.as_bytes(), &format!("component:{id}\tversion:{version}"))?;
    verify_component(payload.as_bytes(), &signature, &signer.key, &id, &version)?;
    finish(a, &format!("{id}.json"), &serde_json::to_vec(&json!({ "payload": payload, "signature": signature }))?)
}

fn finish(a: &Args, name: &str, envelope: &[u8]) -> Res<()> {
    if envelope.len() as u64 > manifest::MAX_MANIFEST_BYTES {
        return Err("the manifest is larger than VoltGet reads".into());
    }
    let path = PathBuf::from(a.need("--out")?).join(name);
    std::fs::write(&path, envelope)?;
    println!("signed: {}", path.display());
    Ok(())
}

fn main() -> std::process::ExitCode {
    let a = Args(std::env::args().skip(1).collect());
    let done = match a.0.first().map(String::as_str) {
        Some("keygen") => keygen(&a),
        Some("app") => app(&a),
        Some("tool") => tool(&a),
        _ => Err("use keygen, app or tool; see the top of examples/release_sign.rs".into()),
    };
    match done {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("NOT DONE: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
