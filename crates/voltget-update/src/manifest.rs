// SPDX-License-Identifier: AGPL-3.0-only
//! The update manifest: one signed file per platform and architecture, read
//! as hostile input.
//!
//! What is published (`windows-x86_64.json`) is an envelope, so the text and
//! its signature always arrive together:
//!
//! ```json
//! { "payload": "<the text below, exactly as signed>", "signature": "<.sig contents>" }
//! ```
//!
//! and the payload is:
//!
//! ```json
//! {
//!   "schema": 1,
//!   "product": "VoltGet",
//!   "channel": "stable",
//!   "platform": "windows",
//!   "arch": "x86_64",
//!   "serial": 1798500000,
//!   "version": "1.2.3",
//!   "build": "ea5d43ae",
//!   "build_number": 10203,
//!   "released": "2026-10-01T12:00:00Z",
//!   "notes": "What changed.",
//!   "packages": [{
//!     "format": "nsis",
//!     "url": "https://github.com/…/VoltGet_1.2.3_x64-setup.exe",
//!     "mirror_url": "https://…/downloads/…/VoltGet_1.2.3_x64-setup.exe",
//!     "size": 12345678,
//!     "sha256": "<64 hex digits>",
//!     "signature": "<contents of the package's .sig file>"
//!   }]
//! }
//! ```
//!
//! Each platform has its own file, so each is released when it is ready.
//! The manifest's signature names the platform, architecture and version
//! (`component:voltget-windows-x86_64\tversion:1.2.3`), so one platform's
//! genuine manifest cannot stand in for another's. `serial` only ever grows:
//! a genuine but older manifest served again is refused by the service.
//! `build` says which build of a version this is, for the log. `build_number`
//! is Android's version code, which decides what is newer there; elsewhere
//! the version alone does, so another build of the same version is never
//! offered as an update.
//! Unknown fields are ignored; a change old versions must not read is a new
//! `schema`. See `docs/UPDATER.md`.

use serde::Deserialize;

use crate::source::AssetPolicy;
use crate::verify::{verify_component, TrustedKey};
use crate::version::AppVersion;
use crate::{FaultCode, Result, UpdateError, PRODUCT};

/// The payload format this version reads.
pub const SCHEMA: u32 = 1;
/// A manifest larger than this is not read.
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
/// Release notes beyond this are cut, with an ellipsis.
pub const MAX_NOTES_CHARS: usize = 8_000;
/// A `.sig` file's contents, base64: about 400 bytes in practice.
pub const MAX_SIGNATURE_LEN: usize = 2_048;
/// No VoltGet installer is anywhere near this.
pub const MAX_PACKAGE_BYTES: u64 = 512 * 1024 * 1024;

/// Which installation an update must fit: the manifest it reads, and the one
/// kind of package it can be updated with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub platform: &'static str,
    pub arch: &'static str,
    /// The package kind, as manifests name it.
    pub format: &'static str,
    /// What such a package's file name ends in.
    pub suffix: &'static str,
    /// What such a file starts with.
    pub magic: &'static [u8],
}

impl Target {
    pub const WINDOWS_X64: Target = Target { platform: "windows", arch: "x86_64", format: "nsis", suffix: ".exe", magic: b"MZ" };
    /// Installed by the system's package manager.
    pub const LINUX_X64_DEB: Target = Target { platform: "linux", arch: "x86_64", format: "deb", suffix: ".deb", magic: b"!<arch>\n" };
    /// Unpacked into the user's own folder.
    pub const LINUX_X64_TAR: Target = Target { platform: "linux", arch: "x86_64", format: "tar.gz", suffix: ".tar.gz", magic: b"\x1f\x8b" };
    pub const ANDROID_ARM64: Target = Target { platform: "android", arch: "aarch64", format: "apk", suffix: ".apk", magic: b"PK\x03\x04" };
    pub const ANDROID_X64: Target = Target { platform: "android", arch: "x86_64", format: "apk", suffix: ".apk", magic: b"PK\x03\x04" };

    /// `windows-x86_64`: the manifest's file name, without `.json`.
    pub fn id(&self) -> String {
        format!("{}-{}", self.platform, self.arch)
    }

    /// What the manifest's signature must say it is for.
    pub fn component(&self) -> String {
        format!("voltget-{}", self.id())
    }
}

/// What a manifest is held against.
#[derive(Debug, Clone, Copy)]
pub struct Rules<'a> {
    pub target: Target,
    pub channel: &'a str,
    /// Where `url` may point.
    pub primary: &'a AssetPolicy,
    /// Where `mirror_url` may point. Without a mirror it is ignored.
    pub mirror: Option<&'a AssetPolicy>,
}

/// A release VoltGet could install, once its package is verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: AppVersion,
    /// Which build of the version, for the log and support.
    pub build: Option<String>,
    /// Android's version code: what decides "newer" there.
    pub build_number: Option<u64>,
    /// Grows with every manifest published for this target.
    pub serial: u64,
    /// As published, if it looked like a date.
    pub published: Option<String>,
    /// Plain text, cleaned and bounded.
    pub notes: String,
    pub asset: Asset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    /// Checked against the source's [`AssetPolicy`].
    pub url: String,
    /// The same file on the fallback, checked against its policy.
    pub mirror_url: Option<String>,
    /// The `.sig` file's contents (base64), not yet verified.
    pub signature: String,
    /// What the package weighs.
    pub size: u64,
    /// Lower-case hex.
    pub sha256: String,
}

#[derive(Deserialize)]
struct Envelope {
    payload: String,
    #[serde(default)]
    signature: Option<String>,
}

#[derive(Deserialize)]
struct Raw {
    schema: u32,
    product: String,
    channel: String,
    platform: String,
    arch: String,
    serial: u64,
    version: String,
    #[serde(default)]
    build: Option<String>,
    #[serde(default)]
    build_number: Option<u64>,
    #[serde(default)]
    released: Option<String>,
    #[serde(default)]
    notes: Option<String>,
    packages: Vec<RawPackage>,
}

#[derive(Deserialize)]
struct RawPackage {
    format: String,
    url: String,
    #[serde(default)]
    mirror_url: Option<String>,
    size: u64,
    sha256: String,
    #[serde(default)]
    signature: Option<String>,
}

fn malformed(why: &str) -> UpdateError {
    UpdateError::new(FaultCode::MalformedManifest, why.to_string())
}

fn signature_text(s: Option<&str>) -> Result<&str> {
    let s = s.map(str::trim).unwrap_or_default();
    if s.is_empty() {
        return Err(UpdateError::new(FaultCode::SignatureMissing, "the release has no signature"));
    }
    if s.len() > MAX_SIGNATURE_LEN || !s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')) {
        return Err(malformed("signature is not base64"));
    }
    Ok(s)
}

/// Split a published file into the signed text and its signature. Shared
/// with the media tools' manifests, which are published the same way.
pub fn open(bytes: &[u8]) -> Result<(String, String)> {
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(UpdateError::new(FaultCode::ManifestTooLarge, "manifest over the size limit"));
    }
    let e: Envelope = serde_json::from_slice(bytes).map_err(|_| malformed("manifest is not the expected JSON"))?;
    let sig = signature_text(e.signature.as_deref())?.to_string();
    Ok((e.payload, sig))
}

/// Read a published manifest: its shape, its addresses, and its signature.
/// Only a release whose manifest VoltGet's key signed comes out.
pub fn read(bytes: &[u8], rules: &Rules, key: &TrustedKey) -> Result<Release> {
    let (payload, signature) = open(bytes)?;
    let release = parse(payload.as_bytes(), rules)?;
    verify_component(payload.as_bytes(), &signature, key, &rules.target.component(), &release.version.to_string())?;
    Ok(release)
}

/// Parse a manifest's payload. Says nothing about who wrote it: [`read`]
/// does.
pub fn parse(payload: &[u8], rules: &Rules) -> Result<Release> {
    let raw: Raw = serde_json::from_slice(payload).map_err(|_| malformed("manifest is not the expected JSON"))?;
    if raw.schema != SCHEMA {
        return Err(malformed("a manifest format this version does not read"));
    }
    if raw.product != PRODUCT || raw.channel != rules.channel {
        return Err(malformed("a manifest for another product or channel"));
    }
    if raw.platform != rules.target.platform || raw.arch != rules.target.arch {
        return Err(UpdateError::new(FaultCode::NoWindowsAsset, "a manifest for another platform"));
    }
    let version = AppVersion::parse(raw.version.trim())?;
    let package = raw
        .packages
        .iter()
        .find(|p| p.format == rules.target.format)
        .ok_or_else(|| UpdateError::new(FaultCode::NoWindowsAsset, "no package of this installation's kind in this release"))?;
    rules.primary.check(&package.url, rules.target.suffix)?;
    let mirror_url = match (&package.mirror_url, rules.mirror) {
        (Some(u), Some(policy)) => {
            policy.check(u, rules.target.suffix)?;
            Some(u.clone())
        }
        _ => None,
    };
    let signature = signature_text(package.signature.as_deref())?;
    if package.size == 0 || package.size > MAX_PACKAGE_BYTES {
        return Err(UpdateError::new(FaultCode::PackageTooLarge, "release size out of range"));
    }
    if !is_sha256(&package.sha256) {
        return Err(malformed("the package's SHA-256 is not one"));
    }
    Ok(Release {
        version,
        build: raw.build.filter(|b| !b.is_empty() && b.len() <= 64 && b.bytes().all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c))),
        build_number: raw.build_number,
        serial: raw.serial,
        published: raw.released.as_deref().and_then(clean_date),
        notes: clean_notes(raw.notes.as_deref().unwrap_or_default()),
        asset: Asset {
            url: package.url.clone(),
            mirror_url,
            signature: signature.to_string(),
            size: package.size,
            sha256: package.sha256.to_ascii_lowercase(),
        },
    })
}

pub(crate) fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A date string kept only if it looks like one (RFC 3339-ish). It is shown,
/// never parsed into anything that matters.
fn clean_date(s: &str) -> Option<String> {
    let s = s.trim();
    let ok = (10..=40).contains(&s.len())
        && s.chars().all(|c| c.is_ascii_digit() || matches!(c, '-' | ':' | 'T' | 'Z' | '+' | '.' | ' '))
        && s.as_bytes()[..4].iter().all(u8::is_ascii_digit);
    ok.then(|| s.to_string())
}

/// Release notes as plain text: no control characters except line breaks
/// and tabs, no bidirectional overrides (which can make text read as
/// something it is not), bounded. HTML is not interpreted anywhere — the
/// renderer shows this as text — so `<script>` stays the literal characters.
pub fn clean_notes(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(MAX_NOTES_CHARS * 4));
    let mut count = 0;
    for c in s.replace("\r\n", "\n").replace(['\u{2028}', '\u{2029}'], "\n").chars() {
        let keep = match c {
            '\n' | '\t' => true,
            c if c.is_control() => false,
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}' => false,
            // Invisible characters that can hide or disguise text.
            '\u{200B}'..='\u{200D}' | '\u{2060}'..='\u{2064}' | '\u{180E}' | '\u{FFF9}'..='\u{FFFB}' => false,
            '\u{E0000}'..='\u{E007F}' => false,
            '\u{FEFF}' => false,
            _ => true,
        };
        if !keep {
            continue;
        }
        if count == MAX_NOTES_CHARS {
            out.push('…');
            break;
        }
        out.push(c);
        count += 1;
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::{DistributionSite, GitHubReleases, UpdateSource};

    const URL: &str = "https://github.com/voltget/voltget/releases/download/v1.2.3/VoltGet_1.2.3_x64-setup.exe";
    const MIRROR: &str = "https://get.example.com/downloads/v1.2.3/VoltGet_1.2.3_x64-setup.exe";

    fn doc() -> serde_json::Value {
        serde_json::json!({
            "schema": 1, "product": "VoltGet", "channel": "stable", "platform": "windows", "arch": "x86_64",
            "serial": 7, "version": "1.2.3", "build": "ea5d43ae", "released": "2026-10-01T12:00:00Z", "notes": "Fixes.",
            "packages": [
                { "format": "zip", "url": "https://evil.example/x", "size": 1, "sha256": "" },
                { "format": "nsis", "url": URL, "mirror_url": MIRROR, "size": 1234, "sha256": "AB".repeat(32), "signature": "c2ln" }
            ]
        })
    }

    fn with(path: &str, v: serde_json::Value) -> Vec<u8> {
        let mut d = doc();
        *d.pointer_mut(path).unwrap_or_else(|| panic!("{path}")) = v;
        d.to_string().into_bytes()
    }

    fn go(b: &[u8]) -> Result<Release> {
        let gh = GitHubReleases::new("voltget", "voltget").unwrap();
        let site = DistributionSite::new("https://get.example.com").unwrap();
        let mirror = Some(site.asset_policy());
        parse(b, &Rules { target: Target::WINDOWS_X64, channel: "stable", primary: gh.asset_policy(), mirror })
    }

    #[test]
    fn a_well_formed_manifest_parses() {
        let r = go(doc().to_string().as_bytes()).unwrap();
        assert_eq!((r.version.to_string().as_str(), r.serial, r.build.as_deref()), ("1.2.3", 7, Some("ea5d43ae")));
        assert_eq!((r.asset.url.as_str(), r.asset.mirror_url.as_deref(), r.asset.size), (URL, Some(MIRROR), 1234));
        assert_eq!(r.asset.sha256, "ab".repeat(32));
        assert_eq!((r.notes.as_str(), r.published.as_deref()), ("Fixes.", Some("2026-10-01T12:00:00Z")));
    }

    #[test]
    fn malformed_and_foreign_manifests_are_refused() {
        let code = |b: &[u8]| go(b).unwrap_err().code;
        for junk in [&b"<html>rate limited</html>"[..], b"{}", b"null"] {
            assert_eq!(code(junk), FaultCode::MalformedManifest);
        }
        for (path, v, want) in [
            ("/schema", serde_json::Value::from(2), FaultCode::MalformedManifest),
            ("/product", "Other".into(), FaultCode::MalformedManifest),
            ("/channel", "beta".into(), FaultCode::MalformedManifest),
            ("/platform", "android".into(), FaultCode::NoWindowsAsset),
            ("/arch", "aarch64".into(), FaultCode::NoWindowsAsset),
            ("/packages/1/format", "apk".into(), FaultCode::NoWindowsAsset),
            ("/version", "1.2".into(), FaultCode::MalformedManifest),
            ("/version", "1.2.3-rc1".into(), FaultCode::MalformedManifest),
            ("/packages/1/signature", "".into(), FaultCode::SignatureMissing),
            ("/packages/1/signature", "not base64!".into(), FaultCode::MalformedManifest),
            ("/packages/1/signature", "A".repeat(MAX_SIGNATURE_LEN + 1).into(), FaultCode::MalformedManifest),
            ("/packages/1/size", 0.into(), FaultCode::PackageTooLarge),
            ("/packages/1/sha256", "abc".into(), FaultCode::MalformedManifest),
        ] {
            assert_eq!(code(&with(path, v.clone())), want, "{path} = {v}");
        }
    }

    #[test]
    fn a_tampered_address_is_refused_on_either_source() {
        for (path, url, code) in [
            ("/packages/1/url", "http://github.com/voltget/voltget/releases/download/v/a.exe", FaultCode::InsecureUrl),
            ("/packages/1/url", "https://evil.example/a.exe", FaultCode::UntrustedHost),
            ("/packages/1/url", "file:///C:/Windows/notepad.exe", FaultCode::InsecureUrl),
            ("/packages/1/url", "https://github.com/voltget/voltget/releases/download/v/a.msi", FaultCode::NoWindowsAsset),
            ("/packages/1/mirror_url", "https://evil.example/downloads/a.exe", FaultCode::UntrustedHost),
            ("/packages/1/mirror_url", "https://get.example.com/other/a.exe", FaultCode::UntrustedHost),
        ] {
            assert_eq!(go(&with(path, url.into())).unwrap_err().code, code, "{url}");
        }
    }

    #[test]
    fn only_a_manifest_signed_for_this_target_and_version_is_read() {
        use crate::testing::TestSigner;
        let s = TestSigner::generate();
        let gh = GitHubReleases::new("voltget", "voltget").unwrap();
        let rules = Rules { target: Target::WINDOWS_X64, channel: "stable", primary: gh.asset_policy(), mirror: None };
        let text = doc().to_string();
        let wrap = |text: &str, sig: &str| serde_json::json!({ "payload": text, "signature": sig }).to_string().into_bytes();
        let sign = |c: &str| s.sign_with_comment(text.as_bytes(), c);
        let good = sign("component:voltget-windows-x86_64\tversion:1.2.3");
        let r = read(&wrap(&text, &good), &rules, &s.key()).unwrap();
        assert!(r.asset.mirror_url.is_none(), "no mirror configured, none used");
        let code = |b: &[u8], k: &TrustedKey| read(b, &rules, k).unwrap_err().code;
        assert_eq!(code(&wrap(&text, &good), &TestSigner::generate().key()), FaultCode::SignatureInvalid);
        assert_eq!(code(&wrap(&text.replace("Fixes.", "Fixed!"), &good), &s.key()), FaultCode::SignatureInvalid);
        assert_eq!(code(&wrap(&text, ""), &s.key()), FaultCode::SignatureMissing);
        for other in ["component:voltget-android-arm64\tversion:1.2.3", "component:voltget-windows-x86_64\tversion:1.2.2", "file:x"] {
            assert_eq!(code(&wrap(&text, &sign(other)), &s.key()), FaultCode::VersionMismatch, "{other}");
        }
        let big = vec![b' '; MAX_MANIFEST_BYTES as usize + 1];
        assert_eq!(code(&big, &s.key()), FaultCode::ManifestTooLarge);
    }

    #[test]
    fn release_notes_are_inert_bounded_text() {
        let hostile = "<script>alert(1)</script>\u{202E}gpj.exe\u{0007}\r\nline\u{200B} two\u{FEFF}\u{E0041}";
        let notes = clean_notes(hostile);
        assert_eq!(notes, "<script>alert(1)</script>gpj.exe\nline two");
        let long = clean_notes(&"é".repeat(MAX_NOTES_CHARS + 50));
        assert_eq!(long.chars().count(), MAX_NOTES_CHARS + 1);
        assert!(long.ends_with('…'));
        assert_eq!(clean_date("<b>soon</b>"), None);
        assert_eq!(clean_date("2026-10-01"), Some("2026-10-01".into()));
    }
}
