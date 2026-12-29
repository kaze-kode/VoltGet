// SPDX-License-Identifier: AGPL-3.0-only
//! Package signatures: the official Tauri updater format.
//!
//! `tauri signer generate` makes a minisign key pair; the **public** key,
//! base64 of its `.pub` file, is built into VoltGet. `tauri build` (with
//! `createUpdaterArtifacts`) or `tauri signer sign` writes `<package>.sig`,
//! base64 of a minisign signature: Ed25519 over the package's BLAKE2b-512
//! hash, plus a *trusted comment* covered by a second signature.
//!
//! Verification here is what the official plugin does, and one thing more.
//! The version a manifest announces is not taken on its word; the plugin compares it with a `version:` field the newest
//! Tauri CLI writes into the trusted comment. The CLI VoltGet builds with
//! writes `file:<name>` instead — `file:VoltGet_1.2.3_x64-setup.exe` — so
//! the version is read from whichever the signed comment carries, and must
//! equal the announced one. A package whose signed comment names no version
//! is refused: without that binding, a tampered manifest could offer an
//! older genuine package as a newer version.
//!
//! Only prehashed signatures are accepted (every `tauri signer` signature
//! is); the legacy form would need the whole package in memory.

use std::io::Read;

use base64::Engine;
use sha2::{Digest, Sha256};

use crate::version::AppVersion;
use crate::{FaultCode, Result, UpdateError, PRODUCT};

/// The public key a package must be signed with.
#[derive(Clone)]
pub struct TrustedKey(minisign_verify::PublicKey);

impl std::fmt::Debug for TrustedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TrustedKey(..)")
    }
}

impl TrustedKey {
    /// From the Tauri form: base64 of the `.pub` file's text.
    pub fn from_tauri(b64: &str) -> Result<Self> {
        let bad = || UpdateError::new(FaultCode::NotConfigured, "not a Tauri updater public key");
        let text = decode_text(b64.trim()).ok_or_else(bad)?;
        minisign_verify::PublicKey::decode(&text).map(Self).map_err(|_| bad())
    }
}

fn decode_text(b64: &str) -> Option<String> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    String::from_utf8(bytes).ok()
}

/// A decoded signature and the version its signed comment names.
struct Signed {
    signature: minisign_verify::Signature,
}

fn decode_signature(sig_b64: &str) -> Result<Signed> {
    let bad = |why: &str| UpdateError::new(FaultCode::SignatureInvalid, why.to_string());
    if sig_b64.trim().is_empty() {
        return Err(UpdateError::new(FaultCode::SignatureMissing, "no signature"));
    }
    let text = decode_text(sig_b64.trim()).ok_or_else(|| bad("signature is not base64 text"))?;
    let signature = minisign_verify::Signature::decode(&text).map_err(|_| bad("signature does not decode"))?;
    Ok(Signed { signature })
}

/// The version a trusted comment names: `version:X`, or `file:` followed by
/// the product's installer name for X. Only meaningful once the comment's
/// own signature has been checked.
pub fn signed_version(trusted_comment: &str) -> Option<AppVersion> {
    let fields = trusted_comment.split('\t');
    let mut from_file = None;
    for field in fields {
        if let Some(v) = field.strip_prefix("version:") {
            return AppVersion::parse(v.trim()).ok();
        }
        if let Some(name) = field.strip_prefix("file:") {
            from_file = version_in_package_name(name.trim());
        }
    }
    from_file
}

/// `VoltGet_1.2.3_x64-setup.exe` → 1.2.3. Anything else → none.
pub fn version_in_package_name(name: &str) -> Option<AppVersion> {
    let rest = name.strip_prefix(PRODUCT)?.strip_prefix('_')?;
    let v = rest.strip_suffix("_x64-setup.exe")?;
    AppVersion::parse(v).ok()
}

/// Verify a package on disk, streaming it, and check that the signed
/// version is `announced` and that it starts with `magic`. `file` must be
/// positioned at the start. Returns the file's SHA-256, in hex.
pub fn verify_file(file: &mut std::fs::File, sig_b64: &str, key: &TrustedKey, announced: &AppVersion, magic: &[u8]) -> Result<String> {
    let signed = decode_signature(sig_b64)?;
    let mut verifier = key.0.verify_stream(&signed.signature).map_err(|e| {
        UpdateError::new(FaultCode::SignatureInvalid, format!("signature not usable with this key: {e}"))
    })?;
    let mut sha = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut first = true;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| UpdateError::new(FaultCode::Storage, format!("reading the staged package: {e}")))?;
        if n == 0 {
            break;
        }
        if first {
            // The right kind of file, or not a package at all. Checked
            // while reading, not trusted: the signature covers these bytes.
            if !buf[..n].starts_with(magic) {
                return Err(UpdateError::new(FaultCode::NotAnInstaller, "the package is not the kind of file it should be"));
            }
            first = false;
        }
        verifier.update(&buf[..n]);
        sha.update(&buf[..n]);
    }
    if first {
        return Err(UpdateError::new(FaultCode::NotAnInstaller, "the package is empty"));
    }
    verifier
        .finalize()
        .map_err(|e| UpdateError::new(FaultCode::SignatureInvalid, format!("signature does not verify: {e}")))?;
    check_version(&signed, announced)?;
    Ok(sha.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Verify a package held in memory. For tests and small packages.
pub fn verify_bytes(data: &[u8], sig_b64: &str, key: &TrustedKey, announced: &AppVersion) -> Result<()> {
    let signed = decode_signature(sig_b64)?;
    if data.len() < 2 || &data[..2] != b"MZ" {
        return Err(UpdateError::new(FaultCode::NotAnInstaller, "the package is not a Windows executable"));
    }
    key.0
        .verify(data, &signed.signature, false)
        .map_err(|e| UpdateError::new(FaultCode::SignatureInvalid, format!("signature does not verify: {e}")))?;
    check_version(&signed, announced)
}

/// Verify a component manifest (a media helper VoltGet installs, Video
/// Intelligence F17) signed with the same key as the app. The signed comment
/// must name exactly this component and version
/// (`component:yt-dlp\tversion:2026.10.01`): without that binding a
/// genuine but older manifest could be replayed as a newer one, or one
/// component's manifest offered as another's.
pub fn verify_component(data: &[u8], sig_b64: &str, key: &TrustedKey, component: &str, version: &str) -> Result<()> {
    let signed = decode_signature(sig_b64)?;
    key.0
        .verify(data, &signed.signature, false)
        .map_err(|e| UpdateError::new(FaultCode::SignatureInvalid, format!("signature does not verify: {e}")))?;
    let comment = signed.signature.trusted_comment();
    let field = |name: &str| comment.split('\t').find_map(|f| f.strip_prefix(name).map(str::trim).map(str::to_string));
    match (field("component:"), field("version:")) {
        (Some(c), Some(v)) if c == component && v == version => Ok(()),
        (Some(c), Some(v)) => Err(UpdateError::new(FaultCode::VersionMismatch, format!("signed as {c} {v}, offered as {component} {version}"))),
        _ => Err(UpdateError::new(FaultCode::VersionMismatch, "the signature names no component and version")),
    }
}

fn check_version(signed: &Signed, announced: &AppVersion) -> Result<()> {
    // Read only now: the trusted comment is attacker-controlled until the
    // global signature over it has verified, which `finalize`/`verify` did.
    match signed_version(signed.signature.trusted_comment()) {
        Some(v) if v == *announced => Ok(()),
        Some(v) => Err(UpdateError::new(
            FaultCode::VersionMismatch,
            format!("the package is signed as {v}, the release says {announced}"),
        )),
        None => Err(UpdateError::new(FaultCode::VersionMismatch, "the signature names no version")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_comes_from_the_signed_comment() {
        let v = |s: &str| signed_version(s).map(|v| v.to_string());
        assert_eq!(v("timestamp:1\tfile:VoltGet_1.2.3_x64-setup.exe").as_deref(), Some("1.2.3"));
        assert_eq!(v("timestamp:1\tfile:x.exe\tversion:2.0.0").as_deref(), Some("2.0.0"));
        assert_eq!(v("version:2.0.0\tfile:VoltGet_1.0.0_x64-setup.exe").as_deref(), Some("2.0.0"));
        for none in [
            "timestamp:1",
            "timestamp:1\tfile:pkg.bin",
            "file:Other_1.2.3_x64-setup.exe",
            "file:VoltGet_1.2_x64-setup.exe",
            "file:VoltGet_1.2.3_x64-setup.exe.zip",
            "file:VoltGet_1.2.3-beta_x64-setup.exe",
            "file:../VoltGet_1.2.3_x64-setup.exe",
        ] {
            assert_eq!(v(none), None, "{none}");
        }
    }

    #[test]
    fn a_public_key_must_be_the_tauri_form() {
        assert!(TrustedKey::from_tauri("").is_err());
        assert!(TrustedKey::from_tauri("not base64").is_err());
        assert!(TrustedKey::from_tauri("aGVsbG8=").is_err());
    }
}
